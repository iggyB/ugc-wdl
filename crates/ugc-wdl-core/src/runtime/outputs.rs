//! The `out/` directory of links to a run's output files (miniwdl's
//! `link_outputs`), and warnings about outputs and struct values.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::rc::Rc;

use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::py::{self, path_really_within};
use ugc_wdl_lang::value::{Array, Data, Map, Pair, Struct, Value};

use super::cache::CallCache;
use super::error::{Class, RunError};
use super::fs::{at, exists, is_dir, is_file, link_or_symlink, make_dirs, symlink_force};
use super::log::Logger;
use super::values::{children, rewrite_env_paths};
use crate::msg;

/// Digits for numbering `n` items as miniwdl does (`ceil(log10(n))`).
fn digits(n: usize) -> usize {
    if n <= 1 { 0 } else { (n - 1).to_string().len() }
}

fn padded(i: usize, width: usize) -> String {
    format!("{i:0width$}")
}

struct Linker<'a> {
    logger: &'a Logger,
    hardlinks: bool,
    run_dir: String,
    cache: &'a CallCache,
    /// The directories still to link file by file (see [`link_outputs`]).
    trees: RefCell<Trees>,
}

/// Directories to link file by file, each with where its links go: for
/// `filework::link_trees`.
pub type Trees = Vec<(String, String)>;

impl Linker<'_> {
    fn link1(&self, target: &str, link: &str, directory: bool) -> Result<(), RunError> {
        let linked = if !self.hardlinks {
            symlink_force(target, link)
        } else if directory {
            // (which can take long: left to the caller)
            let tree = (target.to_string(), link.to_string());
            self.trees.borrow_mut().push(tree);
            return Ok(());
        } else {
            link_or_symlink(target, link).map(|elsewhere| {
                if elsewhere {
                    self.logger.warning(msg!(
                        "output on another file system: symlinked instead of hardlinked",
                        target = target,
                        link = link
                    ));
                }
            })
        };
        linked.map_err(|e| RunError::os_from_to(&e, target, link))
    }

    fn map_paths(&self, v: &Value, dn: &str) -> Result<Value, RunError> {
        let parent = v.expr;
        Ok(match &v.data {
            Data::File(p) | Data::Directory(p) => {
                let directory = matches!(v.data, Data::Directory(_));
                // a URI: link to its download
                let target = if exists(p) {
                    p.to_string()
                } else {
                    match self.cache.get_download(p, directory, None) {
                        Some(t) => t,
                        None => return Ok(v.clone()),
                    }
                };
                let mut target = py::realpath(&target).to_string_lossy().into_owned();
                if !self.hardlinks && path_really_within(&target, py::dirname(&self.run_dir)) {
                    target = py::relpath(&target, &py::realpath(dn).to_string_lossy());
                }
                let link = py::join(dn, py::basename(p.trim_end_matches('/')));
                if exists(dn) || is_dir(dn) {
                    let exists = std::io::Error::from_raw_os_error(libc::EEXIST);
                    return Err(RunError::os(&exists, dn));
                }
                make_dirs(dn)?;
                self.link1(&target, &link, directory)?;
                if directory {
                    let marker = py::join(dn, ".WDL_Directory");
                    fs::write(&marker, "").map_err(at(&marker))?;
                    Value::directory(&link).with_expr(parent)
                } else {
                    Value::file(&link)
                        .map_err(|e| RunError::input(e.message))?
                        .with_expr(parent)
                }
            }
            Data::Array(a) if !a.items.is_empty() => {
                let d = digits(a.items.len());
                let items = a
                    .items
                    .iter()
                    .enumerate()
                    .map(|(i, x)| self.map_paths(x, &py::join(dn, &padded(i, d))))
                    .collect::<Result<Vec<_>, _>>()?;
                Value {
                    data: Data::Array(Rc::new(Array {
                        item_type: a.item_type.clone(),
                        items,
                    })),
                    expr: parent,
                }
            }
            Data::Map(m) if !m.entries.is_empty() => {
                let keys: Vec<String> = m
                    .entries
                    .iter()
                    .map(|(k, _)| k.py_str().trim_matches(['\'', '"']).to_string())
                    .collect();
                let keys_ok = keys.iter().all(|k| path_component_ok(k));
                let d = digits(m.entries.len());
                let entries = m
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(i, (k, x))| {
                        let sub = if keys_ok {
                            keys[i].clone()
                        } else {
                            padded(i, d)
                        };
                        Ok((k.clone(), self.map_paths(x, &py::join(dn, &sub))?))
                    })
                    .collect::<Result<Vec<_>, RunError>>()?;
                Value {
                    data: Data::Map(Rc::new(Map {
                        key_type: m.key_type.clone(),
                        value_type: m.value_type.clone(),
                        entries,
                    })),
                    expr: parent,
                }
            }
            Data::Pair(p) => Value {
                data: Data::Pair(Rc::new(Pair {
                    left_type: p.left_type.clone(),
                    right_type: p.right_type.clone(),
                    left: self.map_paths(&p.left, &py::join(dn, "left"))?,
                    right: self.map_paths(&p.right, &py::join(dn, "right"))?,
                })),
                expr: parent,
            },
            Data::Struct(s) => Value {
                data: Data::Struct(Rc::new(Struct {
                    ty: s.ty.clone(),
                    members: s
                        .members
                        .iter()
                        .map(|(k, x)| Ok((k.clone(), self.map_paths(x, &py::join(dn, k))?)))
                        .collect::<Result<Vec<_>, RunError>>()?,
                    extra: s.extra.clone(),
                })),
                expr: parent,
            },
            _ => v.clone(),
        })
    }
}

/// `[-_a-zA-Z0-9][-_a-zA-Z0-9.]*`
fn path_component_ok(s: &str) -> bool {
    let ok = |c: char| c == '-' || c == '_' || c.is_ascii_alphanumeric();
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if ok(c) => chars.all(|c| ok(c) || c == '.'),
        _ => false,
    }
}

/// Create `run_dir/out/` with links to the output files, and return the outputs
/// with paths to the links (miniwdl's `link_outputs`). With `hardlinks`, a
/// Directory output is linked file by file, which is left to do: those
/// directories are returned too.
pub fn link_outputs(
    cache: &CallCache,
    logger: &Logger,
    outputs: &Env,
    run_dir: &str,
    hardlinks: bool,
    use_relative_output_paths: bool,
) -> Result<(Env, Trees), RunError> {
    let out = py::join(run_dir, "out");
    fs::create_dir(&out).map_err(at(&out))?;
    let linker = Linker {
        logger,
        hardlinks,
        run_dir: run_dir.to_string(),
        cache,
        trees: RefCell::new(Vec::new()),
    };
    if use_relative_output_paths {
        let linked = link_outputs_relative(&linker, outputs, run_dir)?;
        return Ok((linked, linker.trees.into_inner()));
    }
    let items: Vec<(String, Value)> = outputs
        .iter()
        .map(|(name, v)| {
            Ok((
                name.to_string(),
                linker.map_paths(v, &py::join(&out, name))?,
            ))
        })
        .collect::<Result<_, RunError>>()?;
    let mut ans = Bindings::new();
    for (name, v) in items.into_iter().rev() {
        ans = ans.bind(name, v);
    }
    Ok((ans, linker.trees.into_inner()))
}

fn link_outputs_relative(linker: &Linker, outputs: &Env, run_dir: &str) -> Result<Env, RunError> {
    let mut destinations: HashMap<String, String> = HashMap::new();
    let work = py::join(run_dir, "work");
    rewrite_env_paths(outputs, &mut |path, directory| {
        // a URI: link to its download
        let target = if exists(path) {
            path.to_string()
        } else {
            match linker.cache.get_download(path, directory, None) {
                Some(t) => t,
                None => return Ok(Some(path.to_string())),
            }
        };
        let path = target.as_str();
        let real_target = py::realpath(path).to_string_lossy().into_owned();
        let mut rel_link: Option<String> = None;
        if path_really_within(path, &work) {
            if !py::basename(run_dir).starts_with("download-") {
                rel_link = Some(py::relpath(
                    &real_target,
                    &py::realpath(&work).to_string_lossy(),
                ));
            }
        } else {
            // a link in the out/ directory of a call's run directory
            let positions: Vec<usize> = (0..path.len())
                .filter(|&i| path.as_bytes()[i..].starts_with(b"/out/"))
                .collect();
            let mut found = None;
            for &p in positions.iter().rev() {
                if p > 0
                    && (is_file(&py::join(&path[..p], "task.log"))
                        || is_file(&py::join(&path[..p], "workflow.log")))
                {
                    found = Some(p);
                    break;
                }
            }
            if let Some(p) = found
                && p + 5 < path.len()
            {
                rel_link = Some(py::relpath(path, &path[..p + 5]));
            }
        }
        let rel_link = rel_link.unwrap_or_else(|| py::basename(&real_target).to_string());
        let abs_link = py::join(&py::join(run_dir, "out"), &rel_link);
        if destinations
            .get(&abs_link)
            .is_some_and(|t| *t != real_target)
        {
            return Err(RunError::new(
                Class::Other("FileExistsError"),
                format!(
                    "Output filename collision; to allow this, set [file_io] \
                     use_relative_output_paths = false. Affected path: {abs_link}"
                ),
            ));
        }
        make_dirs(py::dirname(&abs_link))?;
        linker.link1(&real_target, &abs_link, directory)?;
        destinations.insert(abs_link.clone(), real_target);
        Ok(Some(abs_link))
    })
}

/// Warn about output files with the same name (miniwdl's
/// `_warn_output_basename_collisions`).
pub fn warn_output_basename_collisions(logger: &Logger, outputs: &Env) {
    let mut by_basename: Vec<(String, BTreeSet<String>)> = Vec::new();
    let _ = rewrite_env_paths(outputs, &mut |path, _| {
        let target = if exists(path) {
            py::realpath(path).to_string_lossy().into_owned()
        } else {
            path.to_string()
        };
        let base = py::basename(&target).to_string();
        match by_basename.iter_mut().find(|(b, _)| *b == base) {
            Some((_, targets)) => {
                targets.insert(target);
            }
            None => by_basename.push((base, BTreeSet::from([target]))),
        }
        Ok(Some(path.to_string()))
    });
    let collisions: Vec<String> = by_basename
        .into_iter()
        .filter(|(_, t)| t.len() > 1)
        .map(|(b, _)| b)
        .collect();
    if !collisions.is_empty() {
        logger.warning(msg!(
            "multiple output files share the same basename; while miniwdl supports this, \
             consider modifying WDL to ensure distinct output basenames",
            basenames = collisions
        ));
    }
}

/// Note keys of struct initializers that the struct type lacks (miniwdl's
/// `_warn_struct_extra`).
pub fn warn_struct_extra(logger: &Logger, decl_name: &str, v: &Value) {
    fn walk(logger: &Logger, decl_name: &str, v: &Value, warned: &mut BTreeSet<String>) {
        if let Data::Struct(s) = &v.data {
            let extra: BTreeSet<String> = s
                .extra
                .iter()
                .filter(|k| !k.starts_with('#'))
                .cloned()
                .collect();
            if extra.difference(warned).next().is_some() {
                logger.notice(msg!(
                    "extraneous keys in struct initializer",
                    decl = decl_name,
                    r#struct = v.ty().to_string(),
                    extra_keys = extra.iter().cloned().collect::<Vec<_>>()
                ));
                warned.extend(extra);
            }
        }
        for ch in children(v) {
            walk(logger, decl_name, &ch, warned);
        }
    }
    walk(logger, decl_name, v, &mut BTreeSet::new());
}

#[cfg(test)]
mod tests {
    use super::*;
    use ugc_wdl_lang::types::Type;

    #[test]
    fn numbering() {
        assert_eq!(digits(1), 0);
        assert_eq!(digits(2), 1);
        assert_eq!(digits(10), 1);
        assert_eq!(digits(11), 2);
        assert_eq!(digits(100), 2);
        assert_eq!(digits(101), 3);
        assert_eq!(padded(3, 2), "03");
        assert_eq!(padded(0, 0), "0");
        assert!(path_component_ok("a.b-c_1"));
        assert!(!path_component_ok(".a"));
        assert!(!path_component_ok("a b"));
    }

    #[test]
    fn out_links() {
        let base = std::env::temp_dir().join(format!(
            "ugc-outputs-test-{}",
            super::super::fs::unique_suffix()
        ));
        let base = base.to_string_lossy().into_owned();
        let run = py::join(&base, "run");
        let work = py::join(&run, "work");
        fs::create_dir_all(&work).unwrap();
        for f in ["a.txt", "b.txt"] {
            fs::write(py::join(&work, f), f).unwrap();
        }
        let files = Value::array(
            Type::file(),
            vec![
                Value::file(&py::join(&work, "a.txt")).unwrap(),
                Value::file(&py::join(&work, "b.txt")).unwrap(),
            ],
        );
        let env: Env = Bindings::new()
            .bind("n", Value::int(1))
            .bind("files", files);
        let hub = super::super::log::Hub::new(super::super::log::Level::Info, false, true);
        let cache = CallCache::disabled(&hub.logger("wdl"));
        let logger = hub.logger("wdl");
        let (linked, _) = link_outputs(&cache, &logger, &env, &run, false, false).unwrap();
        let Data::Array(a) = &linked.resolve("files").unwrap().data else {
            panic!()
        };
        let first = a.items[0].as_str().unwrap().to_string();
        assert_eq!(first, py::join(&run, "out/files/0/a.txt"));
        assert_eq!(
            fs::read_link(&first).unwrap().to_string_lossy(),
            "../../../work/a.txt"
        );
        assert_eq!(fs::read_to_string(&first).unwrap(), "a.txt");
        fs::remove_dir_all(&base).unwrap();
    }
}
