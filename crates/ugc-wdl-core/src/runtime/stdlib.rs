//! How the standard library reaches files while running (miniwdl's
//! `WDL.runtime._stdlib`): in tasks, through the container's path mapping; in
//! workflows, only files supplied as inputs or made by the run.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::PathBuf;

use ugc_wdl_lang::Version;
use ugc_wdl_lang::eval::Files;
use ugc_wdl_lang::py::{self, path_really_within};
use ugc_wdl_lang::types::Type;
use ugc_wdl_lang::value::{EvalError, EvalErrorKind, Result, Value};

use super::cache::{AddPaths, CallCache};
use super::container::Container;
use super::error::{Class, RunError};
use super::fs::{exists, is_dir, is_file};
use super::glob::glob_noting;
use super::log::Logger;
use super::settings::Settings;
use super::values::{rewrite_value_paths, unknown_pos};
use crate::msg;

/// Report a runtime error through expression evaluation, which passes it on
/// unchanged.
pub fn to_eval(e: RunError) -> EvalError {
    let kind = match e.class {
        Class::Input => EvalErrorKind::Input,
        Class::Output => EvalErrorKind::Output,
        _ => EvalErrorKind::Runtime,
    };
    EvalError::new(kind, None, e.into_info().message)
}

/// Whether miniwdl would download the URI (with its default plugins).
pub fn downloadable(uri: &str, directory: bool) -> bool {
    let Some(colon) = uri.find(':').filter(|c| *c > 0) else {
        return false;
    };
    let scheme = &uri[..colon];
    if directory {
        matches!(scheme, "s3" | "gs")
    } else {
        matches!(scheme, "https" | "http" | "ftp" | "s3" | "gs")
    }
}

/// Files for task expressions: inputs and declarations (`inputs_only`), or
/// outputs, where `stdout()`, `stderr()` and `glob()` are available too.
pub struct TaskFiles<'a> {
    pub logger: &'a Logger,
    pub container: &'a RefCell<Container>,
    pub inputs_only: bool,
    pub settings: &'a Settings,
    pub version: Version,
    /// The directory of the task's WDL source (see [`source_dir`]).
    pub source_dir: &'a str,
    /// The paths relative to the source that the task used.
    pub add_paths: &'a RefCell<AddPaths>,
}

impl TaskFiles<'_> {
    /// Whether a path is one WDL 1.2 resolves relative to the source, while
    /// evaluating inputs, declarations, `runtime {}` or the command.
    fn source_relative(&self, path: &str) -> bool {
        self.inputs_only
            && self.version >= Version::V1_2
            && !path.starts_with('/')
            && !downloadable(path, path.ends_with('/'))
    }
}

impl Files for TaskFiles<'_> {
    fn devirtualize(&self, path: &str) -> Result<String> {
        let mut host = self
            .container
            .borrow()
            .host_path(path, self.inputs_only)
            .map_err(to_eval)?;
        if host.is_none() && self.source_relative(path) {
            host = Some(
                source_relative_host_path(
                    self.settings,
                    self.source_dir,
                    self.add_paths,
                    path,
                    "read_*() argument",
                )
                .map_err(to_eval)?,
            );
        }
        match host {
            Some(host) => {
                self.logger
                    .debug(msg!("read_", container = path, host = host));
                Ok(host)
            }
            None => Err(EvalError::new(
                EvalErrorKind::Output,
                None,
                format!("function was passed non-existent file {path}"),
            )),
        }
    }

    fn virtualize(&self, path: &str) -> Result<String> {
        let mut c = self.container.borrow_mut();
        c.add_paths([path]).map_err(to_eval)?;
        let mapped = c
            .input_container_path(path)
            .expect("just added")
            .to_string();
        self.logger
            .debug(msg!("write_", host = path, container = mapped));
        self.logger.info(msg!("wrote", file = mapped));
        Ok(mapped)
    }

    /// A WDL 1.2 path relative to the source, while evaluating inputs and so on,
    /// is mounted in the container like an input.
    fn resolve_source_relative(&self, path: &str) -> Result<String> {
        if !self.source_relative(path) {
            return Ok(path.to_string());
        }
        let directory = path.ends_with('/');
        let host = source_relative_host_path(
            self.settings,
            self.source_dir,
            self.add_paths,
            path,
            "File/Directory StdLib argument",
        )
        .map_err(to_eval)?;
        let key = if directory { format!("{host}/") } else { host };
        let mut c = self.container.borrow_mut();
        c.add_paths([key.as_str()]).map_err(to_eval)?;
        let mapped = c.input_container_path(&key).expect("just added");
        Ok(mapped.trim_end_matches('/').to_string())
    }

    fn write_dir(&self) -> PathBuf {
        PathBuf::from(py::join(&self.container.borrow().host_dir, "write_"))
    }

    fn join_paths_directory(&self) -> Result<String> {
        Ok(self.container.borrow().container_work_dir())
    }

    fn stdout(&self) -> Result<String> {
        Ok(self.container.borrow().container_stdout_txt())
    }

    fn stderr(&self) -> Result<String> {
        Ok(self.container.borrow().container_stderr_txt())
    }

    fn glob(&self, pattern: &str) -> Result<Vec<String>> {
        let output = |m: &str| EvalError::new(EvalErrorKind::Output, None, m);
        if pattern.is_empty() {
            return Err(output("empty glob() pattern"));
        }
        if pattern.starts_with('/') {
            return Err(output(
                "glob() pattern must be relative to task working directory",
            ));
        }
        if pattern.starts_with("..") || pattern.contains("/..") {
            return Err(output("glob() pattern must not use .. uplevels"));
        }
        let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
        let c = self.container.borrow();
        let work = c.host_work_dir();
        let mut unnamed = Vec::new();
        let mut host_files: Vec<String> = glob_noting(&py::join(&work, pattern), &mut unnamed)
            .into_iter()
            .filter(|f| is_file(f))
            .collect();
        // A path in a WDL value is text. miniwdl has such a file among the
        // matches all the same; leaving it out without a word would be worse
        // than failing.
        if let Some((path, _)) = unnamed.iter().find(|(p, within)| *within || p.is_file()) {
            return Err(output(&format!(
                "glob() matched a path that isn't UTF-8, which ugc-wdl can't have in a File: {path:?}"
            )));
        }
        host_files.sort();
        let strip = if work.ends_with('/') {
            work.clone()
        } else {
            format!("{work}/")
        };
        Ok(host_files
            .iter()
            .map(|h| py::join(&c.container_work_dir(), &h[strip.len()..]))
            .collect())
    }
}

/// Files for workflow expressions.
pub struct WorkflowFiles<'a> {
    pub settings: &'a Settings,
    /// Paths supplied as inputs or made by the run (miniwdl's
    /// `fspath_allowlist`); `write_*()` add to it.
    pub allowlist: &'a RefCell<BTreeSet<String>>,
    pub run_dir: &'a str,
    pub cache: &'a CallCache,
    pub version: Version,
    /// The workflow's WDL source file.
    pub abspath: &'a str,
    /// The paths relative to the source that the workflow used.
    pub add_paths: &'a RefCell<AddPaths>,
}

impl WorkflowFiles<'_> {
    /// For a WDL 1.2 path relative to the source: the path it resolves to, which
    /// the workflow may then use.
    fn allow_source_relative(&self, path: &str, desc: &str) -> Result<Option<String>> {
        let directory = path.ends_with('/');
        if self.version < Version::V1_2 || path.starts_with('/') || downloadable(path, directory) {
            return Ok(None);
        }
        let host = source_relative_host_path(
            self.settings,
            &source_dir(self.abspath),
            self.add_paths,
            path,
            desc,
        )
        .map_err(to_eval)?;
        let key = if directory {
            format!("{host}/")
        } else {
            host.clone()
        };
        self.allowlist.borrow_mut().insert(key);
        Ok(Some(host))
    }
}

impl Files for WorkflowFiles<'_> {
    fn devirtualize(&self, path: &str) -> Result<String> {
        let directory = path.ends_with('/');
        // a URI downloaded for the workflow's inputs (looked up as a file even
        // for a directory, as miniwdl does)
        if downloadable(path, directory)
            && let Some(local) = self.cache.get_download(path, false, None)
        {
            return Ok(local);
        }
        let path = self
            .allow_source_relative(path, "read_*() argument")?
            .unwrap_or_else(|| path.to_string());
        let ans = resolve_workflow_path(
            self.settings,
            &self.allowlist.borrow(),
            "read_*() argument",
            &canonical(&path, directory),
            directory,
            false,
        )
        .map_err(to_eval)?;
        Ok(ans.expect("not null_if_missing"))
    }

    /// A file `write_*()` wrote, or an identical one written earlier, from the
    /// call cache (miniwdl's `WorkflowStdLib._virtualize_filename`).
    fn virtualize(&self, path: &str) -> Result<String> {
        let path = self
            .cache
            .written_file(path, self.run_dir)
            .map_err(to_eval)?;
        self.allowlist.borrow_mut().insert(path.clone());
        Ok(path)
    }

    fn resolve_source_relative(&self, path: &str) -> Result<String> {
        if let Some(host) = self.allow_source_relative(path, "File/Directory StdLib argument")? {
            return Ok(host);
        }
        let directory = path.ends_with('/');
        if !path.starts_with('/') && !downloadable(path, directory) {
            let ans = resolve_workflow_path(
                self.settings,
                &self.allowlist.borrow(),
                "File/Directory StdLib argument",
                &canonical(path, directory),
                directory,
                false,
            )
            .map_err(to_eval)?;
            return Ok(ans.expect("not null_if_missing"));
        }
        Ok(path.to_string())
    }

    fn write_dir(&self) -> PathBuf {
        PathBuf::from(py::join(self.run_dir, "write_"))
    }

    fn join_paths_directory(&self) -> Result<String> {
        if self.abspath.is_empty() || self.abspath == "(buffer)" {
            return Err(EvalError::python(
                "join_paths() relative path resolution requires WDL source",
            ));
        }
        Ok(py::dirname(self.abspath).to_string())
    }
}

/// A path as a File or Directory value holds it.
fn canonical(path: &str, directory: bool) -> String {
    let v = if directory {
        Value::directory(path)
    } else {
        Value::file(path).unwrap_or_else(|_| Value::directory(path))
    };
    v.as_str().unwrap_or_default().to_string()
}

/// Check a File or Directory used in a workflow, returning the host path to
/// use, or `None` for a missing file inside an input directory with
/// `null_if_missing` (miniwdl's `_resolve_workflow_path`).
pub fn resolve_workflow_path(
    settings: &Settings,
    allowlist: &BTreeSet<String>,
    desc: &str,
    value: &str,
    isdir: bool,
    null_if_missing: bool,
) -> std::result::Result<Option<String>, RunError> {
    let mut fspath = value.trim_end_matches('/').to_string();
    if isdir {
        fspath.push('/');
    }
    if allowlist.contains(&fspath) || downloadable(&fspath, isdir) {
        return Ok(Some(fspath));
    }
    // inside an input directory
    for parent in allowlist.iter().filter(|p| p.ends_with('/')) {
        if downloadable(parent, true) {
            if fspath.starts_with(parent.as_str()) {
                return Ok(Some(fspath));
            }
            continue;
        }
        if !path_really_within(&fspath, parent) {
            continue;
        }
        let path = fspath.as_str();
        if !super::fs::exists(path) {
            if null_if_missing {
                return Ok(None);
            }
            return Err(RunError::input(format!(
                "{desc} uses nonexistent file/directory: {fspath}"
            )));
        }
        if if isdir { is_dir(path) } else { is_file(path) } {
            return Ok(Some(py::abspath(path).trim_end_matches('/').to_string()));
        }
        return Err(RunError::input(format!(
            "{desc} uses nonexistent file/directory: {fspath}"
        )));
    }
    if !settings.allow_any_input {
        return Err(RunError::input(format!(
            "{desc} uses file/directory not expressly supplied with workflow inputs \
             (to allow, set [file_io] allow_any_input = true): {fspath}"
        )));
    }
    let found = if isdir {
        is_dir(&fspath)
    } else {
        is_file(&fspath)
    };
    if !found {
        return Err(RunError::input(format!(
            "{desc} uses nonexistent file/directory: {fspath}"
        )));
    }
    let fspath = py::abspath(&fspath).trim_end_matches('/').to_string();
    if !path_really_within(&fspath, &settings.root) {
        return Err(RunError::input(format!(
            "{desc} {value} must reside within [file_io] root {}",
            settings.root
        )));
    }
    Ok(Some(fspath))
}

/// The directory of a local WDL source file, ending with `/`, or "" for a
/// source that isn't a local file (miniwdl's `SourceNode.source_dir`).
pub fn source_dir(abspath: &str) -> String {
    if abspath.is_empty() || abspath == "(buffer)" || !abspath.starts_with('/') {
        return String::new();
    }
    py::join(&py::abspath(py::dirname(abspath)), "")
}

/// A File or Directory path resolved against the WDL source's directory.
#[derive(Debug, Default)]
pub struct SourceRelative {
    /// The resolved path, or `None` if it's missing.
    pub value: Option<String>,
    /// For a path that was relative, the resolved path (directories ending with
    /// `/`).
    pub source_path: Option<String>,
    /// For a relative path that's missing, the resolved path.
    pub absent_path: Option<String>,
}

/// Resolve a WDL 1.2 path relative to the source directory `source_dir` (miniwdl's
/// `resolve_source_relative_path`). Absolute paths and URIs are left as they
/// are; relative ones must stay inside the source directory.
pub fn resolve_source_relative_path(
    settings: &Settings,
    source_dir: &str,
    desc: &str,
    value: &str,
    isdir: bool,
) -> std::result::Result<SourceRelative, RunError> {
    if value.starts_with('/') || downloadable(value, isdir) {
        return Ok(SourceRelative {
            value: Some(value.to_string()),
            ..SourceRelative::default()
        });
    }
    if source_dir.is_empty() {
        return Err(RunError::input(format!(
            "relative File/Directory path in {desc} requires a local WDL source file: {value}"
        )));
    }
    let root = if settings.copy_input_files {
        "/".to_string()
    } else {
        py::realpath(&settings.root).to_string_lossy().into_owned()
    };
    if !path_really_within(source_dir, &root) {
        return Err(RunError::input(format!(
            "WDL source directories with source-relative File & Directory inputs must be \
             located within the configured `file_io.root' directory `{root}' unlike \
             `{source_dir}'"
        )));
    }
    let relative = if isdir {
        value.trim_end_matches('/')
    } else {
        value
    };
    let ans = py::normpath(&py::join(source_dir, relative));
    let slash = if isdir { "/" } else { "" };
    let within = path_really_within(&ans, source_dir);
    if within && !path_really_within(&ans, &root) {
        return Err(RunError::input(format!(
            "Source-relative File & Directory inputs must be located within the configured \
             `file_io.root' directory `{root}' unlike `{ans}'"
        )));
    }
    if within && !exists(&ans) {
        return Ok(SourceRelative {
            absent_path: Some(format!("{ans}{slash}")),
            ..SourceRelative::default()
        });
    }
    if within && !(if isdir { is_dir(&ans) } else { is_file(&ans) }) {
        let (kind, expected) = if isdir {
            ("Directory", "directory")
        } else {
            ("File", "file")
        };
        return Err(RunError::input(format!(
            "{kind} path is not a {expected}: {value}"
        )));
    }
    if !within {
        return Err(RunError::input(format!(
            "File/Directory path in {desc} must reside within WDL source directory \
             {source_dir}: {value}"
        )));
    }
    Ok(SourceRelative {
        source_path: Some(format!("{ans}{slash}")),
        value: Some(ans),
        absent_path: None,
    })
}

/// Coerce a value to `ty` and resolve the WDL 1.2 paths relative to the source
/// in it (miniwdl's `resolve_source_relative_paths`). Returns the value, the
/// resolved paths, and the paths for the call cache, including missing ones.
pub fn resolve_source_relative_paths(
    settings: &Settings,
    source_dir: &str,
    value: &Value,
    ty: &Type,
    desc: &str,
) -> std::result::Result<(Value, BTreeSet<String>, AddPaths), RunError> {
    let from_eval = |e| RunError::from_eval(e, &unknown_pos());
    let value = value.coerce(ty).map_err(from_eval)?;
    let mut source_paths = BTreeSet::new();
    let mut add_paths = AddPaths::default();
    let value = rewrite_value_paths(&value, &mut |path, isdir| {
        let r = resolve_source_relative_path(settings, source_dir, desc, path, isdir)?;
        if let Some(absent) = r.absent_path {
            add_paths.add(absent, true);
            return Ok(None);
        }
        if let Some(p) = r.source_path {
            source_paths.insert(p.clone());
            add_paths.add(p, false);
        }
        Ok(r.value)
    })?;
    match value.coerce(ty) {
        Ok(v) => Ok((v, source_paths, add_paths)),
        Err(e) if e.kind == EvalErrorKind::FileNotFound => {
            let detail = match add_paths.absent.iter().next() {
                Some(p) => format!(": {p}"),
                None => String::new(),
            };
            Err(RunError::input(format!(
                "File/Directory path not found in {desc}{detail}"
            )))
        }
        Err(e) => Err(from_eval(e)),
    }
}

/// A path relative to the source that the standard library uses (miniwdl's
/// `_source_relative_host_path`): the resolved path, which must exist.
fn source_relative_host_path(
    settings: &Settings,
    source_dir: &str,
    add_paths: &RefCell<AddPaths>,
    path: &str,
    desc: &str,
) -> std::result::Result<String, RunError> {
    let r = resolve_source_relative_path(settings, source_dir, desc, path, path.ends_with('/'))?;
    let Some(value) = r.value else {
        return Err(RunError::input(format!(
            "File/Directory path not found in {desc}: {path}"
        )));
    };
    if let Some(p) = r.source_path {
        add_paths.borrow_mut().add(p, false);
    }
    Ok(value)
}
