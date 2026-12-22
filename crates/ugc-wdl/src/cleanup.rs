//! `ugc-wdl cleanup`: delete old run directories under a directory of runs,
//! keeping the newest successful runs (`--keep`, 1 by default), the run
//! `_LAST` points to, runs still going, and the parts of other runs that the
//! kept runs use (a call the call cache answered points at the files of the
//! run that made them, and a run given another's output was given the path of
//! a link under that run's `out/`). With `--keep-cached`, the files the call cache's
//! entries point at are kept too, so the cache stays useful.
//!
//! A run is going if a process holds the lock on its top-level log (as both
//! miniwdl and ugc-wdl do while a run goes), or its event stream had a
//! heartbeat in the last 30 seconds without an end.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use ugc_wdl_core::config::{Config, Env as ConfigEnv};
use ugc_wdl_core::runtime::fs::{
    chmod_r_plus, epoch_seconds, is_dir, is_file, is_link, is_locked, unique_suffix,
};
use ugc_wdl_core::runtime::settings::Settings;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use crate::cli::CleanupArgs;

/// The file cleanup leaves in a run directory it has deleted part of: what's
/// left of a run pruned to the calls other runs use, or of one that couldn't
/// be deleted whole. Such a run doesn't count as a successful one to keep.
const PRUNED: &str = ".ugc-pruned";

/// A run directory found under the directory of runs.
#[derive(Debug, Clone)]
pub struct Run {
    /// Its canonical path.
    pub dir: String,
    pub name: String,
    pub succeeded: bool,
    pub going: bool,
}

/// What to do with a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Keep it, and why.
    Keep(&'static str),
    Delete,
    /// Delete all but these paths (task directories, or files and links, the
    /// kept runs use).
    Prune(BTreeSet<String>),
}

fn canonical(path: &str) -> Option<String> {
    fs::canonicalize(path)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Whether `name` looks like a run directory's name (`YYYYMMDD_HHMMSS_name`).
fn run_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() > 16
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'_'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'_'
}

/// Whether the event stream in `dir` says the run is going: it hasn't ended
/// and had an event in the last 30 seconds (a heartbeat comes every 5).
fn heartbeat(dir: &str, now: f64) -> bool {
    let Ok(text) = fs::read_to_string(py::join(dir, ".ugc/events.jsonl")) else {
        return false;
    };
    let mut last = None;
    for line in text.lines().rev().take(50) {
        if let Ok(Json::Object(ev)) = Json::loads(line) {
            if ev
                .iter()
                .any(|(k, v)| k == "kind" && *v == Json::Str("run_finished".into()))
            {
                return false;
            }
            if last.is_none() {
                last = ev
                    .iter()
                    .find(|(k, _)| k == "time")
                    .and_then(|(_, v)| match v {
                        Json::Float(f) => Some(*f),
                        Json::Int(i) => Some(*i as f64),
                        _ => None,
                    });
            }
        }
    }
    last.is_some_and(|t| now - t < 30.0)
}

/// The runs under `root`, oldest first.
pub fn find_runs(root: &str, now: f64) -> Vec<Run> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut runs: Vec<Run> = Vec::new();
    for e in entries.filter_map(Result::ok) {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = py::join(root, &name);
        if !run_name(&name) || is_link(&path) || !is_dir(&path) {
            continue;
        }
        let logs: Vec<String> = ["workflow.log", "task.log"]
            .iter()
            .map(|l| py::join(&path, l))
            .filter(|l| is_file(l))
            .collect();
        let pruned = is_file(&py::join(&path, PRUNED));
        if logs.is_empty() && !pruned {
            continue;
        }
        let Some(dir) = canonical(&path) else {
            continue;
        };
        runs.push(Run {
            succeeded: is_file(&py::join(&path, "outputs.json")) && !pruned,
            going: logs.iter().any(|l| is_locked(l)) || heartbeat(&path, now),
            dir,
            name,
        });
    }
    runs.sort_by(|a, b| a.name.cmp(&b.name));
    runs
}

/// The absolute paths among the strings in a JSON value.
fn json_paths(v: &Json, out: &mut Vec<String>) {
    match v {
        Json::Str(s) if s.starts_with('/') => out.push(s.clone()),
        Json::Array(items) => items.iter().for_each(|i| json_paths(i, out)),
        Json::Object(members) => members.iter().for_each(|(_, m)| json_paths(m, out)),
        _ => {}
    }
}

/// The paths a run directory refers to: where its links point, and the paths
/// in its `inputs.json` and `outputs.json` files.
fn references(dir: &str, out: &mut Vec<String>) -> Result<(), String> {
    let walked = ugc_wdl_core::runtime::fs::walk(dir).map_err(|(e, dir)| py::os_error(&e, &dir))?;
    for entry in walked {
        let root = entry.root.to_string_lossy();
        for name in entry.files.iter().chain(entry.dirs.iter()) {
            let path = entry.root.join(name);
            if path.is_symlink() {
                // (as written, so that the links it leads through are found)
                if let Ok(target) = fs::read_link(&path) {
                    out.push(py::join(&root, &target.to_string_lossy()));
                }
            } else if (name == "inputs.json" || name == "outputs.json")
                && let Ok(Ok(v)) = fs::read_to_string(&path).map(|t| Json::loads(&t))
            {
                json_paths(&v, out);
            }
        }
    }
    Ok(())
}

/// The paths the call cache's entries refer to.
fn cache_references(cache_dir: &str, out: &mut Vec<String>) -> Result<(), String> {
    if !is_dir(cache_dir) {
        return Ok(());
    }
    let walked =
        ugc_wdl_core::runtime::fs::walk(cache_dir).map_err(|(e, dir)| py::os_error(&e, &dir))?;
    for entry in walked {
        for path in entry.file_paths() {
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            if let Ok(Ok(v)) = fs::read_to_string(&path).map(|t| Json::loads(&t)) {
                json_paths(&v, out);
            }
        }
    }
    Ok(())
}

/// Follow the absolute `path` as opening it would: the symbolic links on the
/// way (each where it really is), and where it leads. A run's outputs are
/// links under its `out/` to files in its calls' directories, and the path of
/// such a link is what a later run is given as an input, so the link is needed
/// as much as the file.
fn follow(path: &str) -> (Vec<String>, String) {
    let mut links = Vec::new();
    let mut todo: Vec<String> = path.split('/').rev().map(str::to_string).collect();
    let mut at = String::from("/");
    while let Some(part) = todo.pop() {
        match part.as_str() {
            "" | "." => continue,
            // (`at` has no links in it, so the directory above it is its parent)
            ".." => {
                at = py::dirname(&at).to_string();
                continue;
            }
            _ => {}
        }
        let next = py::join(&at, &part);
        // (ELOOP comes after 40 links)
        match fs::read_link(&next) {
            Ok(target) if links.len() < 40 => {
                let target = target.to_string_lossy().into_owned();
                if target.starts_with('/') {
                    at = String::from("/");
                }
                todo.extend(target.split('/').rev().map(str::to_string));
                links.push(next);
            }
            _ => at = next,
        }
    }
    (links, at)
}

/// What a referenced path inside run `run` keeps: its task's directory (the
/// nearest directory above it with a `task.log`), or the path itself.
fn kept_unit(run: &str, path: &str) -> String {
    let mut p = py::dirname(path).to_string();
    while p.len() > run.len() && p.starts_with(run) {
        if is_file(&py::join(&p, "task.log")) {
            return p;
        }
        p = py::dirname(&p).to_string();
    }
    path.to_string()
}

/// Decide what to do with each run. Fails if it can't tell what the kept runs
/// use.
pub fn plan(
    root: &str,
    runs: &[Run],
    keep: usize,
    cache_dir: Option<&str>,
) -> Result<Vec<(Run, Plan)>, String> {
    let last = canonical(&py::join(root, "_LAST"));
    let newest_ok: BTreeSet<&str> = runs
        .iter()
        .rev()
        .filter(|r| r.succeeded)
        .take(keep)
        .map(|r| r.dir.as_str())
        .collect();
    let mut plans: Vec<(Run, Plan)> = runs
        .iter()
        .map(|r| {
            let p = if r.going {
                Plan::Keep("still going")
            } else if newest_ok.contains(r.dir.as_str()) {
                Plan::Keep("newest successful")
            } else if last.as_deref() == Some(r.dir.as_str()) {
                Plan::Keep("_LAST")
            } else {
                Plan::Delete
            };
            (r.clone(), p)
        })
        .collect();
    // what the kept runs (and the call cache) use, in the others
    let mut cache_refs = Vec::new();
    if let Some(c) = cache_dir {
        cache_references(c, &mut cache_refs)?;
    }
    let used = loop {
        let mut refs = cache_refs.clone();
        for (r, p) in &plans {
            if matches!(p, Plan::Keep(_)) {
                references(&r.dir, &mut refs)?;
            }
        }
        let mut used: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        let mut whole: BTreeSet<usize> = BTreeSet::new();
        for path in refs {
            let (mut needed, target) = follow(&path);
            needed.push(target);
            for (i, (r, p)) in plans.iter().enumerate() {
                if *p != Plan::Delete {
                    continue;
                }
                let inside = format!("{}/", r.dir);
                for path in &needed {
                    if *path == r.dir {
                        whole.insert(i);
                    } else if path.starts_with(&inside) {
                        used.entry(i).or_default().insert(kept_unit(&r.dir, path));
                    }
                }
            }
        }
        if whole.is_empty() {
            break used;
        }
        // a run that is used whole (as a Directory input, say) is kept, and
        // then what it uses matters too
        for i in whole {
            plans[i].1 = Plan::Keep("a kept run uses it");
        }
    };
    for (i, units) in used {
        // (a unit inside another is covered by it)
        let units: BTreeSet<String> = units
            .iter()
            .filter(|u| {
                !units
                    .iter()
                    .any(|o| o != *u && u.starts_with(&format!("{o}/")))
            })
            .cloned()
            .collect();
        plans[i].1 = Plan::Prune(units);
    }
    Ok(plans)
}

/// The paths to delete for a pruned run: everything under `dir` except the
/// kept paths and the directories on the way to them (and the files in
/// those, which are small: logs and the like).
pub fn prune_paths(dir: &str, keep: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let path = py::join(dir, &name);
        if keep.contains(&path) {
            continue;
        }
        let prefix = format!("{path}/");
        if keep.iter().any(|k| k.starts_with(&prefix)) {
            if is_dir(&path) && !is_link(&path) {
                out.extend(prune_paths(&path, keep));
            }
        } else if is_dir(&path) && !is_link(&path) {
            out.push(path);
        }
    }
    out
}

/// A size such as `512 MiB`.
fn bytes(n: i64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", units[u])
    } else {
        format!("{v:.0} {}", units[u])
    }
}

/// What a pruned run keeps, such as `2 calls and 1 other path`.
fn kept_summary(keep: &BTreeSet<String>) -> String {
    let count =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let calls = keep
        .iter()
        .filter(|k| is_file(&py::join(k, "task.log")))
        .count();
    let others = keep.len() - calls;
    match (calls, others) {
        (_, 0) => count(calls, "call", "calls"),
        (0, _) => count(others, "path", "paths"),
        _ => format!(
            "{} and {}",
            count(calls, "call", "calls"),
            count(others, "other path", "other paths")
        ),
    }
}

/// How much deleting each of `paths` frees, in the files' lengths. A file with
/// several hard links is freed only if all of them go, and counts once (for
/// the first path with one of them); what can't be read isn't counted.
fn freed_by(paths: &[String]) -> Vec<u64> {
    use std::os::unix::fs::MetadataExt;
    struct Seen {
        first: usize,
        links: u64,
        of: u64,
        len: u64,
    }
    let mut files: HashMap<(u64, u64), Seen> = HashMap::new();
    for (i, path) in paths.iter().enumerate() {
        let mut stack = vec![PathBuf::from(path)];
        while let Some(p) = stack.pop() {
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() {
                if let Ok(entries) = fs::read_dir(&p) {
                    stack.extend(entries.filter_map(Result::ok).map(|e| e.path()));
                }
            } else if meta.is_file() {
                files
                    .entry((meta.dev(), meta.ino()))
                    .or_insert(Seen {
                        first: i,
                        links: 0,
                        of: meta.nlink(),
                        len: meta.len(),
                    })
                    .links += 1;
            }
        }
    }
    let mut freed = vec![0; paths.len()];
    for f in files.into_values().filter(|f| f.links >= f.of) {
        freed[f.first] += f.len;
    }
    freed
}

/// Delete `path`, taking it out of sight first (as miniwdl's `rmtree_atomic`
/// does) so that it's never seen half there. Directories that can't be
/// written to are made so. If some of it still can't be deleted, what's left
/// goes back under its name, marked as a run cleanup has been at, where the
/// next cleanup will try again: not left hidden.
fn remove(path: &str, run: &str) -> std::io::Result<()> {
    let tmp = py::join(
        py::dirname(path),
        &format!(".ugc-cleanup.{}", unique_suffix()),
    );
    fs::rename(path, &tmp)?;
    let delete = || {
        if is_dir(&tmp) && !is_link(&tmp) {
            fs::remove_dir_all(&tmp)
        } else {
            fs::remove_file(&tmp)
        }
    };
    let mut done = delete();
    if done
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    {
        let _ = chmod_r_plus(&tmp, 0, 0o700);
        done = delete();
    }
    if done.is_err() && fs::rename(&tmp, path).is_ok() {
        let _ = fs::write(py::join(run, PRUNED), PRUNED_NOTE);
    }
    done
}

const PRUNED_NOTE: &str = "ugc-wdl cleanup deleted part of this run directory.\n";

/// What a look at the runs found.
struct Scan {
    plans: Vec<(Run, Plan)>,
    /// The paths to delete: the index of each one's run in `plans`, and the
    /// path.
    doomed: Vec<(usize, String)>,
}

/// Look at the runs under `root` and decide what to delete. `None` if there
/// are no runs.
fn scan(root: &str, keep: usize, cache_dir: Option<&str>) -> Result<Option<Scan>, String> {
    let runs = find_runs(root, epoch_seconds());
    if runs.is_empty() {
        return Ok(None);
    }
    let plans = plan(root, &runs, keep, cache_dir)?;
    let mut doomed = Vec::new();
    for (i, (r, p)) in plans.iter().enumerate() {
        match p {
            Plan::Keep(_) => {}
            Plan::Delete => doomed.push((i, r.dir.clone())),
            Plan::Prune(keep) => {
                doomed.extend(prune_paths(&r.dir, keep).into_iter().map(|p| (i, p)));
            }
        }
    }
    Ok(Some(Scan { plans, doomed }))
}

pub fn cleanup(args: &CleanupArgs) -> ExitCode {
    let root = args
        .dir
        .as_ref()
        .map_or_else(|| ".".to_string(), |d| d.to_string_lossy().into_owned());
    let Some(root) = canonical(&root).filter(|r| is_dir(r)) else {
        eprintln!("ugc-wdl cleanup: no such directory: {root}");
        return ExitCode::from(2);
    };
    let cache_dir = if args.keep_cached {
        let config = match Config::load(args.cfg.as_deref(), ConfigEnv::from_process()) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("ugc-wdl cleanup: {e}");
                return ExitCode::from(2);
            }
        };
        match Settings::load(&config) {
            Ok(s) => Some(s.call_cache_dir),
            Err(e) => {
                eprintln!("ugc-wdl cleanup: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    if let Some(c) = cache_dir.as_deref().filter(|c| !is_dir(c)) {
        eprintln!(
            "ugc-wdl cleanup: --keep-cached keeps nothing more, as there's no call cache at \
             {c} (if the runs used another configuration, give it with --cfg)"
        );
    }
    let cant_tell = |e: String| {
        eprintln!("ugc-wdl cleanup: can't tell what the kept runs use, so nothing deleted: {e}");
        ExitCode::from(1)
    };
    let Scan { plans, mut doomed } = match scan(&root, args.keep, cache_dir.as_deref()) {
        Ok(Some(found)) => found,
        Ok(None) => {
            println!("no runs in {root}");
            return ExitCode::SUCCESS;
        }
        Err(e) => return cant_tell(e),
    };

    // what would go
    let paths: Vec<String> = doomed.iter().map(|(_, p)| p.clone()).collect();
    let mut sizes: HashMap<String, u64> = paths.iter().cloned().zip(freed_by(&paths)).collect();
    let width = plans.iter().map(|(r, _)| r.name.len()).max().unwrap_or(0);
    for (i, (r, p)) in plans.iter().enumerate() {
        let size: u64 = doomed
            .iter()
            .filter(|(run, _)| *run == i)
            .map(|(_, p)| sizes[p])
            .sum();
        match p {
            Plan::Keep(why) => println!("keep    {:width$}  {why}", r.name),
            Plan::Delete => println!("delete  {:width$}  {}", r.name, bytes(size as i64)),
            Plan::Prune(keep) => println!(
                "prune   {:width$}  {} (keeps {} that kept runs use)",
                r.name,
                bytes(size as i64),
                kept_summary(keep)
            ),
        }
    }
    if doomed.is_empty() {
        println!("nothing to delete");
        return ExitCode::SUCCESS;
    }
    let total: u64 = sizes.values().sum();
    if args.dry_run {
        println!("would free {}", bytes(total as i64));
        return ExitCode::SUCCESS;
    }
    if !args.yes {
        if !std::io::stdin().is_terminal() {
            eprintln!("ugc-wdl cleanup: add --yes to delete without asking (or --dry-run)");
            return ExitCode::from(2);
        }
        print!("delete these, freeing {}? [y/N] ", bytes(total as i64));
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().lock().read_line(&mut answer);
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("nothing deleted");
            return ExitCode::from(1);
        }
    }

    // Look again, since runs may have started, ended or come into use since
    // (the question above can wait a long time for its answer): only what
    // would still be deleted now is.
    let now: BTreeSet<String> = match scan(&root, args.keep, cache_dir.as_deref()) {
        Ok(found) => found
            .map(|f| f.doomed.into_iter().map(|(_, p)| p).collect())
            .unwrap_or_default(),
        Err(e) => return cant_tell(e),
    };
    doomed.retain(|(_, path)| {
        let still = now.contains(path);
        if !still {
            sizes.remove(path);
            eprintln!("ugc-wdl cleanup: leaving {path}, which has come into use (or gone)");
        }
        still
    });

    let mut failed = false;
    let mut freed: u64 = 0;
    for (i, path) in &doomed {
        let run = &plans[*i].0.dir;
        if matches!(plans[*i].1, Plan::Prune(_)) {
            let _ = fs::write(py::join(run, PRUNED), PRUNED_NOTE);
        }
        match remove(path, run) {
            Ok(()) => freed += sizes[path],
            Err(e) => {
                eprintln!("ugc-wdl cleanup: {}", py::os_error(&e, path));
                failed = true;
            }
        }
    }
    if failed {
        println!(
            "freed {} (not counting what couldn't be deleted whole)",
            bytes(freed as i64)
        );
        ExitCode::from(1)
    } else {
        println!("freed {}", bytes(freed as i64));
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_names() {
        assert!(run_name("20261008_152333_align"));
        assert!(!run_name("20261008_152333_"));
        assert!(!run_name("_LAST"));
        assert!(!run_name("2026100_1523330_align"));
    }

    #[test]
    fn follow_finds_the_links_on_the_way() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-cleanup-follow-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        fs::create_dir_all(dir.join("run/call-t/work")).unwrap();
        fs::create_dir_all(dir.join("run/out/o")).unwrap();
        let d = canonical(dir.to_str().unwrap()).unwrap();
        fs::write(dir.join("run/call-t/work/x"), "").unwrap();
        use std::os::unix::fs::symlink;
        symlink(format!("{d}/run/call-t/work/x"), dir.join("run/out/o/x")).unwrap();
        symlink("run", dir.join("latest")).unwrap();
        symlink("../out/./o/x", dir.join("run/call-t/again")).unwrap();
        symlink("loop", dir.join("loop")).unwrap();

        let file = format!("{d}/run/call-t/work/x");
        assert_eq!(follow(&file), (vec![], file.clone()));
        assert_eq!(
            follow(&format!("{d}/latest/call-t/again")),
            (
                vec![
                    format!("{d}/latest"),
                    format!("{d}/run/call-t/again"),
                    format!("{d}/run/out/o/x")
                ],
                file.clone()
            )
        );
        // what isn't there is where it would be, and a loop ends
        assert_eq!(
            follow(&format!("{d}/latest/../run/gone/y")),
            (vec![format!("{d}/latest")], format!("{d}/run/gone/y"))
        );
        assert_eq!(follow(&format!("{d}/loop")).0.len(), 40);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn scratch(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("ugc-cleanup-{name}-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        canonical(dir.to_str().unwrap()).unwrap()
    }

    /// A made-up finished run in `root`.
    fn fake_run(root: &str, name: &str, inputs: &str) -> String {
        let dir = py::join(root, name);
        fs::create_dir_all(py::join(&dir, "call-t/work")).unwrap();
        for (file, text) in [
            ("workflow.log", ""),
            ("outputs.json", "{}"),
            ("inputs.json", inputs),
            ("call-t/task.log", ""),
            ("call-t/work/x", "x"),
        ] {
            fs::write(py::join(&dir, file), text).unwrap();
        }
        dir
    }

    #[test]
    fn a_run_used_whole_is_kept_with_what_it_uses() {
        let root = scratch("whole");
        let a = fake_run(&root, "20260101_000001_a", "{}");
        // b was given a file of a's, and c all of b (as a Directory)
        let b = fake_run(
            &root,
            "20260101_000002_b",
            &format!(r#"{{"f": "{a}/call-t/work/x"}}"#),
        );
        fake_run(&root, "20260101_000003_c", &format!(r#"{{"d": "{b}"}}"#));
        let runs = find_runs(&root, 0.0);
        let plans: Vec<Plan> = plan(&root, &runs, 1, None)
            .unwrap()
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert_eq!(
            plans,
            [
                Plan::Prune([format!("{a}/call-t")].into()),
                Plan::Keep("a kept run uses it"),
                Plan::Keep("newest successful")
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_run_cleanup_has_been_at_is_not_a_success_to_keep() {
        let root = scratch("pruned");
        let a = fake_run(&root, "20260101_000001_a", "{}");
        let b = fake_run(&root, "20260101_000002_b", "{}");
        fs::write(py::join(&b, PRUNED), PRUNED_NOTE).unwrap();
        // and what's left of one that couldn't be deleted, without its logs
        let c = py::join(&root, "20260101_000003_c");
        fs::create_dir_all(py::join(&c, "call-t")).unwrap();
        fs::write(py::join(&c, PRUNED), PRUNED_NOTE).unwrap();
        let runs = find_runs(&root, 0.0);
        let plans = plan(&root, &runs, 1, None).unwrap();
        let what: Vec<(&str, &Plan)> = plans.iter().map(|(r, p)| (r.dir.as_str(), p)).collect();
        assert_eq!(
            what,
            [
                (a.as_str(), &Plan::Keep("newest successful")),
                (b.as_str(), &Plan::Delete),
                (c.as_str(), &Plan::Delete)
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sizes_count_a_file_once_and_only_if_all_its_links_go() {
        let root = scratch("sizes");
        for d in ["a", "b", "kept"] {
            fs::create_dir(py::join(&root, d)).unwrap();
        }
        let path = |p: &str| py::join(&root, p);
        fs::write(path("a/own"), [0; 100]).unwrap();
        fs::write(path("a/shared"), [0; 1000]).unwrap();
        fs::hard_link(path("a/shared"), path("b/shared")).unwrap();
        fs::write(path("b/held"), [0; 10_000]).unwrap();
        fs::hard_link(path("b/held"), path("kept/held")).unwrap();
        std::os::unix::fs::symlink(path("kept/held"), path("a/link")).unwrap();
        assert_eq!(freed_by(&[path("a")]), [100]);
        assert_eq!(freed_by(&[path("a"), path("b")]), [1100, 0]);
        assert_eq!(
            freed_by(&[path("b"), path("a"), path("gone")]),
            [1000, 100, 0]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remove_deletes_directories_that_are_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("remove");
        let run = fake_run(&root, "20260101_000001_a", "{}");
        let work = py::join(&run, "call-t/work");
        fs::set_permissions(&work, fs::Permissions::from_mode(0o500)).unwrap();
        remove(&run, &run).unwrap();
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn prune_keeps_the_way_to_kept_paths() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-cleanup-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let d = dir.to_str().unwrap().to_string();
        for p in [
            "call-a/work",
            "call-b/work",
            "call-s/call-c/work",
            "call-s/call-d/work",
        ] {
            fs::create_dir_all(dir.join(p)).unwrap();
        }
        fs::write(dir.join("workflow.log"), "").unwrap();
        fs::write(dir.join("call-s/call-c/task.log"), "").unwrap();
        fs::write(dir.join("call-s/call-c/work/x"), "").unwrap();
        let keep: BTreeSet<String> = [kept_unit(&d, &format!("{d}/call-s/call-c/work/x"))].into();
        assert_eq!(keep, [format!("{d}/call-s/call-c")].into());
        let gone = prune_paths(&d, &keep);
        assert_eq!(
            gone,
            [
                format!("{d}/call-a"),
                format!("{d}/call-b"),
                format!("{d}/call-s/call-d")
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
