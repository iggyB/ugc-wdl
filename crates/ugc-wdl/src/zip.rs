//! Source archives, as miniwdl's `WDL.Zip` makes and opens them: `ugc-wdl
//! zip` packs a WDL document, everything it imports, default inputs and other
//! files into a zip (or tar) file with a MANIFEST.json, and `ugc-wdl run`
//! runs such an archive (a zip file, a URL of one, or an unpacked directory).

use std::process::ExitCode;
use std::sync::Mutex;

use ugc_wdl_core::msg;
use ugc_wdl_core::runtime::fs::{exists, gettempdir, is_dir, is_file, lexists, make_temp_dir};
use ugc_wdl_core::runtime::log::{Hub, Level, Logger};
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::typed::Document;
use ugc_wdl_lang::{LoadOptions, py};

use crate::archive;
use crate::check::Report;
use crate::cli::ZipArgs;
use crate::run::{InputArgs, die, input_failure, runner_input};

/// An error miniwdl doesn't catch, which ends it with a Python traceback and
/// exit status 1: the exception's class and message.
pub(crate) struct Crash {
    pub class: &'static str,
    pub message: String,
}

impl Crash {
    fn input(message: impl Into<String>) -> Crash {
        Crash {
            class: "InputError",
            message: message.into(),
        }
    }

    fn os(e: &std::io::Error, path: &str) -> Crash {
        Crash {
            class: py::os_error_class(e),
            message: py::os_error(e, path),
        }
    }
}

static TEMP_DIRS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A temporary directory (as Python's `tempfile.TemporaryDirectory`), deleted
/// when dropped, or by [`remove_temp_dirs`] on an early exit.
pub(crate) struct TempDir(pub String);

impl TempDir {
    fn new(parent: &str, prefix: &str) -> std::io::Result<TempDir> {
        let path = make_temp_dir(parent, prefix)?;
        TEMP_DIRS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(path.clone());
        Ok(TempDir(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        TEMP_DIRS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|d| *d != self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Delete the temporary directories still in use, before exiting.
pub(crate) fn remove_temp_dirs() {
    let dirs = std::mem::take(&mut *TEMP_DIRS.lock().unwrap_or_else(|e| e.into_inner()));
    for dir in dirs.iter().rev() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Until a run starts (and stops at a signal in its own way), or for a command
/// that runs nothing, a signal ends the process with the temporary
/// directories removed: those made here, and those of downloads going on.
/// Without this the signal's default action leaves them behind.
pub(crate) struct UntilTheRun(std::sync::Arc<std::sync::atomic::AtomicBool>);

pub(crate) fn exit_cleanly_on_signals() -> UntilTheRun {
    use std::sync::atomic::Ordering;
    use ugc_wdl_core::runtime::signals;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    signals::install();
    std::thread::spawn(move || {
        while !stopped.load(Ordering::SeqCst) {
            if let Some(signal) = signals::received() {
                remove_temp_dirs();
                ugc_wdl_lang::http::remove_download_dirs();
                std::process::exit(128 + signal);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
    UntilTheRun(stop)
}

impl Drop for UntilTheRun {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// `ugc-wdl zip` (miniwdl's `zip_wdl`).
pub fn zip(args: &ZipArgs) -> ExitCode {
    let _signals = exit_cleanly_on_signals();
    let options = LoadOptions {
        path: args
            .language
            .path
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        check_quant: !args.language.no_quant_check,
        no_outside_imports: args.language.no_outside_imports,
        ..LoadOptions::default()
    };
    let doc = match ugc_wdl_lang::load(&args.top_wdl, &options) {
        Ok(doc) => doc,
        Err(e) => {
            let mut report = Report::default();
            let status = report.top_level(&e, options.check_quant, false);
            eprint!("{}", report.text);
            return ExitCode::from(status);
        }
    };
    let level = if args.language.debug {
        Level::Debug
    } else {
        Level::Info
    };
    let hub = Hub::new(level, false, std::env::var_os("NO_COLOR").is_some());
    let logger = hub.logger("miniwdl-zip");

    let mut inputs = None;
    if let Some(input) = args.input.as_deref().filter(|i| !i.is_empty()) {
        let input_args = InputArgs {
            input: Some(input),
            ..InputArgs::default()
        };
        match runner_input(&doc, &input_args, None) {
            Ok((_, _, json)) => inputs = Some(json),
            Err(stop) => return input_failure(&stop.error),
        }
    }
    let meta = Json::Object(vec![(
        "ugc-wdl".into(),
        Json::Object(vec![(
            "version".into(),
            Json::Str(format!("v{}", env!("CARGO_PKG_VERSION"))),
        )]),
    )]);
    let output = match args.output.as_deref().filter(|o| !o.is_empty()) {
        Some(output) => output.to_string(),
        None => format!("{}.zip", py::basename(&args.top_wdl)),
    };
    if exists(&output) && !args.force {
        die(&format!("{output} already exists; add --force to override"));
    }
    let format = if output.ends_with(".tar") {
        Format::Tar
    } else {
        Format::Zip
    };
    let built = build(
        &doc,
        &output,
        &logger,
        inputs.as_ref(),
        Some(&meta),
        format,
        &args.additional_files,
    );
    match built {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}: {}", e.class, e.message);
            ExitCode::from(1)
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Format {
    Zip,
    Tar,
}

/// The archive of `top`, everything it imports, `inputs` as its default input
/// JSON and the additional files, with a MANIFEST.json (miniwdl's
/// `Zip.build`).
pub(crate) fn build(
    top: &Document,
    archive: &str,
    logger: &Logger,
    inputs: Option<&Json>,
    meta: Option<&Json>,
    format: Format,
    additional_files: &[String],
) -> Result<(), Crash> {
    let (stage, zip_paths, wdls) = build_source_dir(top, logger)?;
    let dir = stage.0.as_str();

    // MANIFEST.json, roughly following the Amazon Genomics CLI's
    let mut manifest = vec![(
        "mainWorkflowURL".to_string(),
        Json::Str(py::basename(&top.abspath).to_string()),
    )];
    if let Some(meta) = meta.filter(|m| !is_empty_object(m)) {
        manifest.push(("meta".into(), meta.clone()));
    }
    if let Some(inputs) = inputs.filter(|i| !is_empty_object(i)) {
        manifest.push((
            "inputFileURLs".into(),
            Json::Array(vec![Json::Str("default_input.json".into())]),
        ));
        write(&py::join(dir, "default_input.json"), &inputs.dumps(Some(2)))?;
    }
    let manifest = Json::Object(manifest);
    write(&py::join(dir, "MANIFEST.json"), &manifest.dumps(Some(2)))?;
    logger.debug(format!("manifest = {}", manifest.dumps(None)));
    if !additional_files.is_empty() {
        add_additional_files(dir, additional_files, &zip_paths, &wdls, logger)?;
    }

    let spool = TempDir::new(&gettempdir(), "miniwdl_zip_").map_err(|e| Crash::os(&e, ""))?;
    let spool_file = py::join(&spool.0, py::basename(archive));
    logger.info(format!("Prepare archive {spool_file} from directory {dir}"));
    create_reproducible_archive(dir, &spool_file, format)?;
    let parent = py::dirname(archive);
    if !parent.is_empty() {
        std::fs::create_dir_all(parent).map_err(|e| Crash::os(&e, parent))?;
    }
    logger.info(format!("Move archive to destination {archive}"));
    move_file(&spool_file, archive)
}

fn is_empty_object(j: &Json) -> bool {
    matches!(j, Json::Object(members) if members.is_empty())
}

fn write(path: &str, text: &str) -> Result<(), Crash> {
    std::fs::write(path, text).map_err(|e| Crash::os(&e, path))
}

/// The archive path of each document, by absolute path or URL.
type ZipPaths = Vec<(String, String)>;

/// Every document, by absolute path or URL, in miniwdl's order.
type Wdls<'a> = Vec<(String, &'a Document)>;

/// What [`walk_following_links`] calls for each directory: with its path, its
/// subdirectories (which it may change) and its other entries.
type WalkVisit<'v> = dyn FnMut(&str, &mut Vec<String>, &[String]) -> Result<(), Crash> + 'v;

fn zip_path<'a>(zip_paths: &'a ZipPaths, abspath: &str) -> &'a str {
    zip_paths
        .iter()
        .find(|(p, _)| p == abspath)
        .map_or("", |(_, z)| z.as_str())
}

/// Write the documents into a temporary directory at their archive paths, with
/// their imports rewritten to match.
fn build_source_dir<'a>(
    top: &'a Document,
    logger: &Logger,
) -> Result<(TempDir, ZipPaths, Wdls<'a>), Crash> {
    // the directory (or URL) of the main document
    let main_dir = format!("{}/", py::dirname(&top.abspath).trim_end_matches('/'));

    // every document, by absolute path
    let mut wdls: Wdls = Vec::new();
    let mut queue = vec![top];
    while let Some(doc) = queue.pop() {
        queue.extend(doc.imports.iter().map(|imp| &*imp.doc));
        match wdls.iter_mut().find(|(p, _)| *p == doc.abspath) {
            Some(entry) => entry.1 = doc,
            None => wdls.push((doc.abspath.clone(), doc)),
        }
    }

    let zip_paths = build_zip_paths(&main_dir, &wdls, logger);
    let stage = TempDir::new(&gettempdir(), "miniwdl_zip_").map_err(|e| Crash::os(&e, ""))?;
    for (abspath, doc) in &wdls {
        let lines = rewrite_imports(doc, &zip_paths, logger)?;
        let path = py::join(&stage.0, zip_path(&zip_paths, abspath));
        std::fs::create_dir_all(py::dirname(&path)).map_err(|e| Crash::os(&e, &path))?;
        let mut text = String::new();
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
        write(&path, &text)?;
    }
    Ok((stage, zip_paths, wdls))
}

/// Where each document goes in the archive: its path relative to the main
/// document's directory, or for one outside it, under `__outside_wdl/`.
fn build_zip_paths(main_dir: &str, wdls: &[(String, &Document)], logger: &Logger) -> ZipPaths {
    let mut ans = Vec::new();
    let mut outside = false;
    for (abspath, _) in wdls {
        let zip_path = if abspath.starts_with(main_dir) {
            py::relpath(abspath, main_dir)
        } else {
            // under __outside_wdl/, vaguely reproducing the directory structure
            let abspath2 = abspath.replace("://", "_");
            let main_dir2 = main_dir.replace("://", "_");
            let mut prefix: String = abspath2
                .chars()
                .zip(main_dir2.chars())
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a)
                .collect();
            if !prefix.is_empty() && !prefix.ends_with('/') {
                prefix = format!("{}/", py::dirname(&prefix));
            }
            outside = true;
            let rest: String = abspath2.chars().skip(prefix.chars().count()).collect();
            format!("__outside_wdl/{rest}")
        };
        logger.info(format!("{zip_path} <= {abspath}"));
        ans.push((abspath.clone(), zip_path));
    }
    if outside {
        logger.warning(
            "One or more source files are imported from outside the top-level WDL's directory. \
             The source archive will store them under __outside_wdl/ and WDL import statements \
             will be rewritten to match.",
        );
    }
    ans
}

/// The document's source lines with its imports changed to the imported
/// documents' paths in the archive, relative to its own.
fn rewrite_imports(
    doc: &Document,
    zip_paths: &ZipPaths,
    logger: &Logger,
) -> Result<Vec<String>, Crash> {
    let assertion = || Crash {
        class: "AssertionError",
        message: String::new(),
    };
    let mut lines: Vec<String> = doc.source.split('\n').map(str::to_string).collect();
    let dir = py::dirname(zip_path(zip_paths, &doc.abspath));
    for imp in &doc.imports {
        let new_uri = py::relpath(zip_path(zip_paths, &imp.doc.abspath), dir);
        let mut found = false;
        for lineno in imp.pos.line.saturating_sub(1) as usize..imp.pos.end_line as usize {
            let line = lines.get(lineno).cloned().ok_or_else(assertion)?;
            for quot in ['"', '\''] {
                let pattern = format!("{quot}{}{quot}", imp.uri);
                if line.contains(&pattern) {
                    if new_uri.contains(quot) {
                        return Err(assertion());
                    }
                    found = true;
                    let line2 = line.replace(&pattern, &format!("{quot}{new_uri}{quot}"));
                    if line != line2 {
                        logger.debug(doc.abspath.as_str());
                        logger.debug(format!("  {line}"));
                        logger.debug(format!("  => {line2}"));
                        lines[lineno] = line2;
                    }
                }
            }
        }
        if !found {
            return Err(assertion());
        }
    }
    Ok(lines)
}

/// Copy the additional files, directories and glob matches into the archive's
/// directory, at their paths relative to the directories of the documents.
fn add_additional_files(
    zip_dir: &str,
    additional_files: &[String],
    zip_paths: &ZipPaths,
    wdls: &[(String, &Document)],
    logger: &Logger,
) -> Result<(), Crash> {
    let listed: Vec<String> = additional_files.iter().map(|f| py::repr(f)).collect();
    logger.debug(format!("Additional files: [{}]", listed.join(", ")));
    let source_dirs = additional_source_dirs(zip_paths, wdls)?;
    if source_dirs.is_empty() {
        return Err(Crash::input(
            "Additional files require local WDL source files",
        ));
    }

    // archive path => the real path of the file copied there
    let mut copied: Vec<(String, String)> = Vec::new();
    for pattern in additional_files {
        let mut matches = if has_magic(pattern) {
            glob(pattern)
        } else {
            vec![pattern.clone()]
        };
        matches.sort();
        if matches.is_empty() {
            return Err(Crash::input(format!(
                "Additional file pattern matched nothing: {pattern}"
            )));
        }
        for m in &matches {
            if !lexists(m) {
                return Err(Crash::input(format!("Additional file not found: {m}")));
            }
            additional_files_from_path(m, &source_dirs, &mut |src, dest| {
                let real = py::realpath(src).to_string_lossy().into_owned();
                if let Some((_, earlier)) = copied.iter().find(|(d, _)| *d == dest) {
                    // overlapping globs may name the same file twice
                    if *earlier == real {
                        return Ok(());
                    }
                    return Err(Crash::input(format!(
                        "Additional file overwrites existing path: {dest}"
                    )));
                }
                let dest_path = py::join(zip_dir, &dest);
                if exists(&dest_path) || lexists(&dest_path) {
                    return Err(Crash::input(format!(
                        "Additional file overwrites existing path: {dest}"
                    )));
                }
                if !py::path_really_within(&dest_path, zip_dir) {
                    return Err(Crash::input(format!(
                        "Invalid additional file destination: {dest}"
                    )));
                }
                let parent = py::dirname(&dest_path);
                std::fs::create_dir_all(parent).map_err(|e| Crash::os(&e, parent))?;
                let data = std::fs::read(src).map_err(|e| Crash::os(&e, src))?;
                std::fs::write(&dest_path, data).map_err(|e| Crash::os(&e, &dest_path))?;
                logger.info(format!("{dest} <= {src}"));
                copied.push((dest, real));
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// Each local document's directory, with its directory in the archive, longest
/// first (so that a nested directory wins over its parent).
fn additional_source_dirs(
    zip_paths: &ZipPaths,
    wdls: &[(String, &Document)],
) -> Result<Vec<(String, String)>, Crash> {
    let mut ans: Vec<(String, String)> = Vec::new();
    for (abspath, zip_path) in zip_paths {
        let Some((_, doc)) = wdls.iter().find(|(p, _)| p == abspath) else {
            continue;
        };
        let source_dir = if doc.abspath.starts_with('/') {
            py::join(&py::abspath(py::dirname(&doc.abspath)), "")
        } else {
            String::new()
        };
        let source_dir = source_dir.trim_end_matches('/').to_string();
        if source_dir.is_empty() || !is_file(abspath) {
            continue;
        }
        let archive_dir = py::dirname(zip_path).to_string();
        match ans.iter().find(|(d, _)| *d == source_dir) {
            Some((_, a)) if *a != archive_dir => {
                return Err(Crash::input(format!(
                    "Cannot place additional files relative to ambiguous WDL source directory: \
                     {source_dir}"
                )));
            }
            Some(_) => {}
            None => ans.push((source_dir, archive_dir)),
        }
    }
    ans.sort_by_key(|(d, _)| std::cmp::Reverse(d.chars().count()));
    Ok(ans)
}

/// The files at `path` (itself, or those in the directory), each with its
/// archive path, after checking it's within a document's directory.
fn additional_files_from_path(
    path: &str,
    source_dirs: &[(String, String)],
    each: &mut dyn FnMut(&str, String) -> Result<(), Crash>,
) -> Result<(), Crash> {
    let path = py::abspath(path);
    additional_dest(&path, source_dirs)?;
    if !is_dir(&path) {
        return each(&path, additional_dest(&path, source_dirs)?);
    }
    let mut visited: Vec<String> = Vec::new();
    walk_following_links(&path, &mut |dirpath, dirnames, filenames| {
        // (checking each directory again, as the walk follows links)
        additional_dest(dirpath, source_dirs)?;
        let real = py::realpath(dirpath).to_string_lossy().into_owned();
        if visited.contains(&real) {
            dirnames.clear();
            return Ok(());
        }
        visited.push(real);
        let mut keep = Vec::new();
        for name in dirnames.drain(..) {
            let dir = py::join(dirpath, &name);
            if additional_dest(&dir, source_dirs).is_err() {
                return Err(Crash::input(format!(
                    "Additional directory contains unsafe symlink or path: {dir}"
                )));
            }
            // (avoiding loops, such as data/back -> ..)
            if !visited.contains(&py::realpath(&dir).to_string_lossy().into_owned()) {
                keep.push(name);
            }
        }
        *dirnames = keep;
        for name in filenames {
            let file = py::join(dirpath, name);
            let dest = additional_dest(&file, source_dirs)?;
            each(&file, dest)?;
        }
        Ok(())
    })
}

/// Python's `os.walk(top, followlinks=True)`, top-down, with sorted names;
/// `visit` may change the subdirectories to walk.
fn walk_following_links(top: &str, visit: &mut WalkVisit) -> Result<(), Crash> {
    let Ok(entries) = std::fs::read_dir(top) else {
        return Ok(());
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_dir(&py::join(top, &name)) {
            dirs.push(name);
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    visit(top, &mut dirs, &files)?;
    for name in dirs {
        walk_following_links(&py::join(top, &name), visit)?;
    }
    Ok(())
}

/// The archive path of an additional file or directory, which (and whose link
/// target) must be within one of the documents' directories.
fn additional_dest(path: &str, source_dirs: &[(String, String)]) -> Result<String, Crash> {
    if !(is_file(path) || is_dir(path)) {
        return Err(Crash::input(format!(
            "Additional path is neither a file nor a directory: {path}"
        )));
    }
    // links in the parent directory resolved (as the documents' directories are),
    // but not the file itself, so that a link keeps its own name
    let real_path = py::join(
        &py::realpath(py::dirname(path)).to_string_lossy(),
        py::basename(path),
    );
    for (source_dir, archive_dir) in source_dirs {
        let relpath = py::relpath(&real_path, &py::realpath(source_dir).to_string_lossy());
        if relpath.starts_with("../") || relpath == ".." {
            continue;
        }
        if py::path_really_within(path, source_dir) {
            return Ok(py::normpath(&py::join(archive_dir, &relpath)));
        }
    }
    Err(Crash::input(format!(
        "Additional path must reside within a WDL source directory: {path}"
    )))
}

/// Archive the directory's files in order of their paths, with no times.
fn create_reproducible_archive(dir: &str, output: &str, format: Format) -> Result<(), Crash> {
    let mut paths = Vec::new();
    list_files(dir, "", &mut paths).map_err(|e| Crash::os(&e, dir))?;
    // (by path components, as Python compares paths)
    paths.sort_by(|a, b| a.split('/').cmp(b.split('/')));
    let mut files = Vec::with_capacity(paths.len());
    for rel in paths {
        let src = py::join(dir, &rel);
        let data = std::fs::read(&src).map_err(|e| Crash::os(&e, &src))?;
        files.push((rel, data));
    }
    let bytes = match format {
        Format::Zip => archive::write_zip(&files),
        Format::Tar => archive::write_tar(&files),
    };
    std::fs::write(output, bytes).map_err(|e| Crash::os(&e, output))
}

fn list_files(dir: &str, rel: &str, out: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(py::join(dir, rel))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let kind = entry.file_type()?;
        if kind.is_dir() {
            list_files(dir, &rel, out)?;
        } else if kind.is_file() || kind.is_symlink() {
            out.push(rel);
        }
    }
    Ok(())
}

/// Python's `shutil.move` of a file.
fn move_file(src: &str, dst: &str) -> Result<(), Crash> {
    let mut dst = dst.to_string();
    if is_dir(&dst) {
        dst = py::join(&dst, py::basename(src));
        if exists(&dst) {
            return Err(Crash {
                class: "shutil.Error",
                message: format!("Destination path '{dst}' already exists"),
            });
        }
    }
    if std::fs::rename(src, &dst).is_err() {
        // (across file systems)
        std::fs::copy(src, &dst).map_err(|e| Crash::os(&e, &dst))?;
        std::fs::remove_file(src).map_err(|e| Crash::os(&e, src))?;
    }
    Ok(())
}

/// Python's `glob.has_magic`.
fn has_magic(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

/// Python's `glob.glob(pattern, recursive=True)`.
fn glob(pattern: &str) -> Vec<String> {
    let mut out = Vec::new();
    iglob(pattern, false, &mut out);
    if (pattern.is_empty() || pattern.starts_with("**"))
        && out.first().is_some_and(String::is_empty)
    {
        out.remove(0);
    }
    out
}

/// Python's `os.path.split`.
fn split_path(p: &str) -> (&str, &str) {
    let i = p.rfind('/').map_or(0, |i| i + 1);
    let (head, tail) = p.split_at(i);
    let trimmed = head.trim_end_matches('/');
    (if trimmed.is_empty() { head } else { trimmed }, tail)
}

fn iglob(pathname: &str, dironly: bool, out: &mut Vec<String>) {
    let (dirname, basename) = split_path(pathname);
    if !has_magic(pathname) {
        let found = if basename.is_empty() {
            // (a pattern ending with a slash matches only directories)
            is_dir(dirname)
        } else {
            lexists(pathname)
        };
        if found {
            out.push(pathname.to_string());
        }
        return;
    }
    let in_dir = |dir: &str| -> Vec<String> {
        if !has_magic(basename) {
            glob0(dir, basename)
        } else if basename == "**" {
            glob2(dir, dironly)
        } else {
            glob1(dir, basename, dironly)
        }
    };
    if dirname.is_empty() {
        out.extend(in_dir(""));
        return;
    }
    let dirs = if dirname != pathname && has_magic(dirname) {
        let mut dirs = Vec::new();
        iglob(dirname, true, &mut dirs);
        dirs
    } else {
        vec![dirname.to_string()]
    };
    for dir in dirs {
        for name in in_dir(&dir) {
            out.push(py::join(&dir, &name));
        }
    }
}

/// The names in a directory (subdirectories only, if `dironly`).
fn listdir(dir: &str, dironly: bool) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(if dir.is_empty() { "." } else { dir }) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| !dironly || e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn glob0(dir: &str, basename: &str) -> Vec<String> {
    let found = if basename.is_empty() {
        is_dir(dir)
    } else {
        lexists(&py::join(dir, basename))
    };
    if found {
        vec![basename.to_string()]
    } else {
        Vec::new()
    }
}

fn glob1(dir: &str, pattern: &str, dironly: bool) -> Vec<String> {
    let pat = FnPattern::new(pattern);
    listdir(dir, dironly)
        .into_iter()
        .filter(|n| is_hidden(pattern) || !is_hidden(n))
        .filter(|n| pat.matches(n))
        .collect()
}

fn glob2(dir: &str, dironly: bool) -> Vec<String> {
    let mut out = Vec::new();
    if dir.is_empty() || is_dir(dir) {
        out.push(String::new());
    }
    rlistdir(dir, dironly, &mut out);
    out
}

fn rlistdir(dir: &str, dironly: bool, out: &mut Vec<String>) {
    for name in listdir(dir, dironly) {
        if is_hidden(&name) {
            continue;
        }
        let path = if dir.is_empty() {
            name.clone()
        } else {
            py::join(dir, &name)
        };
        out.push(name.clone());
        let mut below = Vec::new();
        rlistdir(&path, dironly, &mut below);
        out.extend(below.into_iter().map(|y| py::join(&name, &y)));
    }
}

/// A shell-style pattern as Python's `fnmatch` reads it.
struct FnPattern(Vec<FnToken>);

enum FnToken {
    Star,
    Any,
    Char(char),
    Set {
        negate: bool,
        ranges: Vec<(char, char)>,
    },
}

impl FnPattern {
    /// (following `fnmatch.translate`)
    fn new(pattern: &str) -> FnPattern {
        let p: Vec<char> = pattern.chars().collect();
        let n = p.len();
        let mut tokens = Vec::new();
        let mut i = 0;
        while i < n {
            let c = p[i];
            i += 1;
            match c {
                '*' => {
                    if !matches!(tokens.last(), Some(FnToken::Star)) {
                        tokens.push(FnToken::Star);
                    }
                }
                '?' => tokens.push(FnToken::Any),
                '[' => {
                    let mut j = i;
                    if j < n && p[j] == '!' {
                        j += 1;
                    }
                    if j < n && p[j] == ']' {
                        j += 1;
                    }
                    while j < n && p[j] != ']' {
                        j += 1;
                    }
                    if j >= n {
                        tokens.push(FnToken::Char('['));
                        continue;
                    }
                    tokens.push(fn_set(&p, i, j));
                    i = j + 1;
                }
                c => tokens.push(FnToken::Char(c)),
            }
        }
        FnPattern(tokens)
    }

    fn matches(&self, name: &str) -> bool {
        let s: Vec<char> = name.chars().collect();
        fn go(t: &[FnToken], s: &[char]) -> bool {
            match t.first() {
                None => s.is_empty(),
                Some(FnToken::Star) => (0..=s.len()).any(|k| go(&t[1..], &s[k..])),
                Some(tok) => {
                    let Some(&c) = s.first() else {
                        return false;
                    };
                    let ok = match tok {
                        FnToken::Any => true,
                        FnToken::Char(x) => *x == c,
                        FnToken::Set { negate, ranges } => {
                            ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi) != *negate
                        }
                        FnToken::Star => unreachable!(),
                    };
                    ok && go(&t[1..], &s[1..])
                }
            }
        }
        go(&self.0, &s)
    }
}

/// The set `p[i..j]` (between the brackets), split into chunks at the hyphens
/// that make ranges, with empty ranges dropped, as `fnmatch.translate` does.
fn fn_set(p: &[char], start: usize, j: usize) -> FnToken {
    let mut i = start;
    let mut chunks: Vec<Vec<char>> = Vec::new();
    if p[i..j].contains(&'-') {
        let mut k = if p[i] == '!' { i + 2 } else { i + 1 };
        while let Some(off) = p.get(k..j).and_then(|s| s.iter().position(|&c| c == '-')) {
            let at = k + off;
            chunks.push(p[i..at].to_vec());
            i = at + 1;
            k = at + 3;
        }
        let chunk = p[i..j].to_vec();
        if chunk.is_empty() {
            if let Some(last) = chunks.last_mut() {
                last.push('-');
            }
        } else {
            chunks.push(chunk);
        }
        for k in (1..chunks.len()).rev() {
            let (Some(&a), Some(&b)) = (chunks[k - 1].last(), chunks[k].first()) else {
                continue;
            };
            if a > b {
                let tail: Vec<char> = chunks[k][1..].to_vec();
                chunks[k - 1].pop();
                chunks[k - 1].extend(tail);
                chunks.remove(k);
            }
        }
    } else {
        chunks.push(p[i..j].to_vec());
    }
    // the chunks' characters, with each junction between chunks a range
    let mut negate = false;
    let mut chars: Vec<(char, bool)> = Vec::new(); // (character, starts a range)
    for (ci, chunk) in chunks.iter().enumerate() {
        for (k, &c) in chunk.iter().enumerate() {
            if ci == 0 && k == 0 && c == '!' {
                negate = true;
                continue;
            }
            chars.push((c, ci + 1 < chunks.len() && k + 1 == chunk.len()));
        }
    }
    // (an empty set matches nothing, or negated, any character)
    let mut ranges = Vec::new();
    let mut k = 0;
    while k < chars.len() {
        let (c, range) = chars[k];
        if range && k + 1 < chars.len() {
            ranges.push((c, chars[k + 1].0));
            k += 2;
        } else {
            ranges.push((c, c));
            k += 1;
        }
    }
    FnToken::Set { negate, ranges }
}

/// The source to run, once a source zip is opened: the WDL document and the
/// zip's default input file, with the temporary directories they're in.
pub(crate) struct SourceZip {
    pub main_wdl: String,
    pub input_file: Option<String>,
    _dirs: Vec<TempDir>,
}

/// Open `uri` for `run` if it's a source zip: a `.zip` file or URL, or a
/// directory with a MANIFEST.json (miniwdl's `unpack_source_zip`).
pub(crate) fn unpack_source_zip(
    logger: &Logger,
    uri: &str,
    root: &str,
) -> Result<SourceZip, Crash> {
    let mut dirs = Vec::new();
    let mut source_zip = uri.to_string();
    if is_dir(uri) {
        logger.notice(msg!("assuming directory is unpacked source zip", dir = uri));
    } else {
        if !uri.ends_with(".zip") {
            return Ok(SourceZip {
                main_wdl: uri.to_string(),
                input_file: None,
                _dirs: dirs,
            });
        }
        if ugc_wdl_lang::http::is_url(uri) {
            let dir = TempDir::new(&gettempdir(), "miniwdl_run_zip_download_")
                .map_err(|e| Crash::os(&e, ""))?;
            source_zip = py::join(&dir.0, py::basename(url_path(uri)));
            dirs.push(dir);
            logger.notice(msg!("downloading source zip", uri = uri, zip = source_zip));
            let data = ugc_wdl_lang::http::download(uri).map_err(|e| Crash {
                class: e.class,
                message: e.message,
            })?;
            std::fs::write(&source_zip, data).map_err(|e| Crash::os(&e, &source_zip))?;
        }
    }
    let real_root = py::realpath(root).to_string_lossy().into_owned();
    let tempdir_parent = (!py::path_really_within(&gettempdir(), &real_root)).then_some(real_root);
    let (main_wdl, input_file) = unpack(&source_zip, tempdir_parent.as_deref(), &mut dirs)?;
    logger.notice(msg!(
        "opened source zip",
        zip = source_zip,
        main_wdl = main_wdl,
        input_file = input_file
    ));
    Ok(SourceZip {
        main_wdl,
        input_file,
        _dirs: dirs,
    })
}

/// The path of a URL (as Python's `urllib.parse.urlsplit(url).path`).
fn url_path(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = &rest[rest.find(['/', '?', '#']).unwrap_or(rest.len())..];
    &rest[..rest.find(['?', '#']).unwrap_or(rest.len())]
}

/// Unpack a source archive into a temporary directory (or use a MANIFEST.json,
/// or a directory with one, where it is), returning the absolute paths of the
/// main document and the default input file (miniwdl's `Zip.unpack`).
fn unpack(
    archive_fn: &str,
    tempdir_parent: Option<&str>,
    dirs: &mut Vec<TempDir>,
) -> Result<(String, Option<String>), Crash> {
    let mut archive_fn = archive_fn.to_string();
    if is_dir(&archive_fn) {
        archive_fn = py::join(&archive_fn, "MANIFEST.json");
    }
    let manifest_fn = if py::basename(&archive_fn) == "MANIFEST.json" {
        archive_fn.clone()
    } else {
        let parent = tempdir_parent.map_or_else(gettempdir, str::to_string);
        let dir = TempDir::new(&parent, "miniwdl_run_zip_").map_err(|_| {
            let mut m =
                "Unable to create temporary directory for unpacking source archive".to_string();
            if let Some(p) = tempdir_parent {
                m.push_str(&format!(
                    " under {p}; set TMPDIR to a writable directory under file_io.root"
                ));
            }
            Crash::input(m)
        })?;
        let unreadable = || Crash::input(format!("Unreadable source archive {archive_fn}"));
        // (shutil.unpack_archive, which knows the format by the file's extension)
        if !archive_fn.ends_with(".zip") {
            return Err(unreadable());
        }
        let data = std::fs::read(&archive_fn).map_err(|_| unreadable())?;
        archive::unpack_zip(&data, &dir.0).map_err(|_| unreadable())?;
        let manifest_fn = py::join(&dir.0, "MANIFEST.json");
        dirs.push(dir);
        manifest_fn
    };

    let invalid = || Crash::input(format!("Missing or invalid MANIFEST.json in {archive_fn}"));
    let text = std::fs::read(&manifest_fn).map_err(|_| invalid())?;
    let text = std::str::from_utf8(&text).map_err(|_| invalid())?;
    let manifest = Json::loads(text).map_err(|_| invalid())?;
    let Json::Object(manifest) = manifest else {
        return Err(invalid());
    };
    // (Python's dict keeps the last of a repeated key)
    let get = |key: &str| {
        manifest
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    };
    let Some(Json::Str(main_wdl)) = get("mainWorkflowURL") else {
        return Err(invalid());
    };
    let input_file = match get("inputFileURLs") {
        Some(Json::Array(files)) => match files.first() {
            Some(Json::Str(f)) if !f.is_empty() => Some(f.clone()),
            _ => None,
        },
        _ => None,
    };

    let dn = py::abspath(py::dirname(&manifest_fn));
    let main_wdl = py::join(&dn, main_wdl);
    let input_file = input_file.map(|f| py::join(&dn, &f));
    let ok = |f: &str| is_file(f) && py::path_really_within(f, &dn);
    if !ok(&main_wdl) || input_file.as_deref().is_some_and(|f| !ok(f)) {
        return Err(Crash::input(format!(
            "MANIFEST.json refers to missing or invalid files in {archive_fn}"
        )));
    }
    Ok((main_wdl, input_file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch() {
        let m = |p: &str, s: &str| FnPattern::new(p).matches(s);
        assert!(m("*.txt", "a.txt"));
        assert!(!m("*.txt", "a.txtx"));
        assert!(m("?.t*", "a.t"));
        assert!(m("[a-c]x", "bx"));
        assert!(!m("[!a-c]x", "bx"));
        assert!(m("[!a-c]x", "dx"));
        assert!(m("[]]", "]"));
        assert!(m("[a-]", "-"));
        assert!(!m("[z-a]x", "zx"));
        assert!(m("[!z-a]x", "zx"));
        assert!(m("[!]", "[!]"));
        assert!(m("a[", "a["));
        assert!(m("[a-b-c]", "-"));
        assert!(m("[a-b-c]", "c"));
        assert!(!m("[a-b-c]", "x"));
    }

    #[test]
    fn url_paths() {
        assert_eq!(url_path("https://h/x/y.zip?a=b"), "/x/y.zip");
        assert_eq!(url_path("http://h"), "");
        assert_eq!(url_path("https://h/a.zip#f"), "/a.zip");
    }

    #[test]
    fn splits() {
        assert_eq!(split_path("a/b"), ("a", "b"));
        assert_eq!(split_path("/a"), ("/", "a"));
        assert_eq!(split_path("a//b/"), ("a//b", ""));
        assert_eq!(split_path("b"), ("", "b"));
    }
}
