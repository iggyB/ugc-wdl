//! The runs in a directory, newest first, for the Runs pane.

use std::fs;
use std::path::Path;

use ugc_wdl_lang::py;

use super::model::{mtime, natural_cmp, read_error_class};

#[derive(Debug, Clone)]
pub struct RunEntry {
    pub dir: String,
    pub base: String,
    pub started: Option<f64>,
    pub ended: Option<f64>,
    /// `done`, `failed: CLASS`, `running`, or `stopped` (no outputs, no error
    /// and no recent events).
    pub state: String,
    pub calls: usize,
    pub failed: usize,
    /// Whether `_LAST` points at it.
    pub last: bool,
}

/// At most this many runs are listed.
const LIMIT: usize = 200;

/// The runs in `root`: its subdirectories that look like run directories.
pub fn list(root: &str, now: f64) -> Vec<RunEntry> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let last = fs::canonicalize(py::join(root, "_LAST"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let mut dirs: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') && !n.starts_with('_'))
        .filter(|n| {
            let d = py::join(root, n);
            ["workflow.log", "task.log", ".ugc/events.jsonl"]
                .iter()
                .any(|f| Path::new(&py::join(&d, f)).is_file())
        })
        .collect();
    // (newest first: the names start with a timestamp)
    dirs.sort_by(|a, b| natural_cmp(b, a));
    dirs.truncate(LIMIT);
    dirs.into_iter()
        .map(|base| {
            let dir = py::join(root, &base);
            let canon = fs::canonicalize(&dir)
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            entry(&dir, &base, now, last.is_some() && canon == last)
        })
        .collect()
}

fn entry(dir: &str, base: &str, now: f64, last: bool) -> RunEntry {
    let started = mtime(&py::join(dir, "inputs.json")).or_else(|| mtime(dir));
    let outputs = py::join(dir, "outputs.json");
    let error = py::join(dir, "error.json");
    let events = py::join(dir, ".ugc/events.jsonl");
    let (state, ended) = if Path::new(&outputs).is_file() {
        ("done".to_string(), mtime(&outputs))
    } else if Path::new(&error).is_file() {
        let class = read_error_class(&error).unwrap_or_else(|| "error".into());
        (format!("failed: {class}"), mtime(&error))
    } else if mtime(&events).is_some_and(|t| now - t < 15.0) {
        ("running".to_string(), None)
    } else {
        ("stopped".to_string(), mtime(&events))
    };
    let (calls, failed) = count_tasks(dir);
    RunEntry {
        dir: dir.to_string(),
        base: base.to_string(),
        started,
        ended,
        state,
        calls,
        failed,
        last,
    }
}

/// The tasks run in a run directory (those with a `task.log`), and how many
/// failed (with an `error.json`), looking at no more than a few thousand
/// directories.
fn count_tasks(dir: &str) -> (usize, usize) {
    let mut budget = 5000usize;
    let mut stack = vec![dir.to_string()];
    let (mut calls, mut failed) = (0, 0);
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.filter_map(|e| e.ok()) {
            if budget == 0 {
                return (calls, failed);
            }
            budget -= 1;
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("call-") || name == "download" || d.ends_with("/download")) {
                continue;
            }
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let path = py::join(&d, &name);
            if Path::new(&py::join(&path, "task.log")).is_file() {
                calls += 1;
                if Path::new(&py::join(&path, "error.json")).is_file() {
                    failed += 1;
                }
            }
            stack.push(path);
        }
    }
    (calls, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_runs_newest_first() {
        let root = std::env::temp_dir().join(format!(
            "ugc-tui-runs-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let mk = |name: &str, files: &[(&str, &str)]| {
            let d = root.join(name);
            fs::create_dir_all(&d).unwrap();
            for (f, text) in files {
                let p = d.join(f);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, text).unwrap();
            }
        };
        mk(
            "20260101_000000_a",
            &[
                ("workflow.log", ""),
                ("outputs.json", "{}"),
                ("call-t/task.log", ""),
                ("call-t/outputs.json", "{}"),
            ],
        );
        mk(
            "20260102_000000_b",
            &[
                ("workflow.log", ""),
                (
                    "error.json",
                    r#"{"error": "RunFailed", "cause": {"error": "CommandFailed"}}"#,
                ),
                ("call-u-0/task.log", ""),
                ("call-u-0/error.json", "{}"),
                ("call-u-1/task.log", ""),
            ],
        );
        mk("notes", &[("readme.txt", "")]);
        std::os::unix::fs::symlink("20260102_000000_b", root.join("_LAST")).unwrap();
        let runs = list(root.to_str().unwrap(), 0.0);
        let names: Vec<&str> = runs.iter().map(|r| r.base.as_str()).collect();
        assert_eq!(names, ["20260102_000000_b", "20260101_000000_a"]);
        assert_eq!(runs[0].state, "failed: CommandFailed");
        assert_eq!((runs[0].calls, runs[0].failed, runs[0].last), (2, 1, true));
        assert_eq!(
            (runs[1].state.as_str(), runs[1].calls, runs[1].last),
            ("done", 1, false)
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
