//! The log files of a call (or of the run), read as they grow.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use ugc_wdl_lang::py;

use super::model::{Call, mtime};

/// At most this much of the end of a file is read.
const MAX_BYTES: u64 = 4 << 20;

/// The files to show for a task's directory, and for a workflow's.
pub const TASK_FILES: &[&str] = &[
    "stderr.txt",
    "stdout.txt",
    "task.log",
    "command",
    "inputs.json",
    "outputs.json",
];
pub const WORKFLOW_FILES: &[&str] = &["workflow.log", "inputs.json", "outputs.json", "error.json"];

/// The files to show for a call (or with `None`, the run).
pub fn files_for(call: Option<&Call>, task_run: bool) -> &'static [&'static str] {
    match call {
        Some(c) if !c.subworkflow => TASK_FILES,
        Some(_) => WORKFLOW_FILES,
        None if task_run => TASK_FILES,
        None => WORKFLOW_FILES,
    }
}

/// A file's lines, from its end if it's long.
#[derive(Debug, Default, Clone)]
pub struct Loaded {
    pub path: String,
    pub exists: bool,
    pub size: u64,
    pub mtime: Option<f64>,
    pub lines: Vec<String>,
    /// Whether only the end was read.
    pub partial: bool,
}

impl Loaded {
    /// Read `path`, unless it's unchanged since `self` was.
    pub fn load(&mut self, path: &str) -> bool {
        let meta = std::fs::metadata(path);
        let (size, mt) = match &meta {
            Ok(m) => (m.len(), mtime(path)),
            Err(_) => (0, None),
        };
        if path == self.path && meta.is_ok() == self.exists && size == self.size && mt == self.mtime
        {
            return false;
        }
        *self = Loaded {
            path: path.to_string(),
            exists: meta.is_ok(),
            size,
            mtime: mt,
            lines: Vec::new(),
            partial: false,
        };
        if !self.exists {
            return true;
        }
        let Ok(mut f) = File::open(path) else {
            return true;
        };
        let start = size.saturating_sub(MAX_BYTES);
        if start > 0 {
            self.partial = true;
            let _ = f.seek(SeekFrom::Start(start));
        }
        let mut buf = Vec::new();
        let _ = f.take(size - start).read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<String> = text.split('\n').map(clean).collect();
        if lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        if self.partial && !lines.is_empty() {
            // (the first line is cut)
            lines.remove(0);
        }
        self.lines = lines;
        true
    }
}

/// A line as it can be shown: tabs expanded, other control characters (such as
/// color codes' escapes) dropped.
fn clean(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    // (how many characters `out` has, to place the tab stops)
    let mut column = 0;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\t' => {
                let n = 8 - column % 8;
                out.push_str(&" ".repeat(n));
                column += n;
            }
            '\u{1b}' => {
                // skip an escape sequence: ESC [ ... final byte
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            }
            '\r' => {}
            c if c.is_control() => {}
            c => {
                out.push(c);
                column += 1;
            }
        }
    }
    out
}

/// The last `n` lines of a file that have anything on them, as they can be
/// shown, reading only its end (for a glance at a log that may be huge and is
/// looked at again for every frame).
pub fn last_lines(path: &str, n: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    const END: u64 = 64 << 10;
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let size = f.metadata().map_or(0, |m| m.len());
    let from = size.saturating_sub(END);
    let mut bytes = Vec::new();
    if f.seek(SeekFrom::Start(from)).is_err() || f.take(END).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if from > 0 && !lines.is_empty() {
        // (the first is the end of a line that began before what was read)
        lines.remove(0);
    }
    let mut last: Vec<String> = lines
        .into_iter()
        .rev()
        .map(clean)
        .filter(|l| !l.trim().is_empty())
        .take(n)
        .collect();
    last.reverse();
    last
}

/// The path of one of a call's files.
pub fn path_of(run_dir: &str, call: Option<&str>, file: &str) -> String {
    match call {
        Some(id) if id != "." => py::join(&py::join(run_dir, id), file),
        _ => py::join(run_dir, file),
    }
}

/// Where a call's `file` is for the try the call is on, and which try that
/// is: a task's standard error and output are kept for each try (stderr.txt,
/// then stderr2.txt and so on). The latest there is, so that a task waiting
/// to be tried again still shows why it failed.
pub fn attempt_path(run_dir: &str, call: Option<&str>, attempt: i64, file: &str) -> (String, i64) {
    if let Some(stem) = file
        .strip_suffix(".txt")
        .filter(|s| matches!(*s, "stderr" | "stdout"))
    {
        let mut n = attempt;
        while n > 1 {
            let path = path_of(run_dir, call, &format!("{stem}{n}.txt"));
            if std::path::Path::new(&path).exists() {
                return (path, n);
            }
            n -= 1;
        }
    }
    (path_of(run_dir, call, file), 1)
}

/// The lines of `lines` that contain `needle`, ignoring case.
pub fn matches(lines: &[String], needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    let needle = needle.to_lowercase();
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.to_lowercase().contains(&needle))
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_try() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-tries-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let call = dir.join("call-t");
        std::fs::create_dir_all(&call).unwrap();
        let run = dir.to_str().unwrap();
        let at = |attempt, file| attempt_path(run, Some("call-t"), attempt, file);
        let path = |name: &str| call.join(name).to_str().unwrap().to_string();
        std::fs::write(path("stderr.txt"), "").unwrap();
        std::fs::write(path("stderr2.txt"), "").unwrap();
        assert_eq!(at(1, "stderr.txt"), (path("stderr.txt"), 1));
        assert_eq!(at(2, "stderr.txt"), (path("stderr2.txt"), 2));
        // (the third try hasn't written anything yet)
        assert_eq!(at(3, "stderr.txt"), (path("stderr2.txt"), 2));
        assert_eq!(at(3, "stdout.txt"), (path("stdout.txt"), 1));
        // (only those two are kept for each try)
        assert_eq!(at(3, "task.log"), (path("task.log"), 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lines_are_cleaned() {
        assert_eq!(clean("a\tb"), "a       b");
        // tab stops count characters shown, not bytes or what was dropped
        assert_eq!(clean("\t|"), "        |");
        assert_eq!(clean("12345678\t|"), "12345678        |");
        assert_eq!(
            clean("\u{e9}\u{e9}\t\u{1b}[1mb\tc"),
            "\u{e9}\u{e9}      b       c"
        );
        let wide = clean(&"x\t".repeat(50_000));
        assert_eq!(wide.len(), 400_000);
        assert_eq!(clean("\u{1b}[31mred\u{1b}[0m\r"), "red");
    }

    #[test]
    fn the_end_of_a_big_file() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-tail-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stderr.txt");
        let path = path.to_str().unwrap();
        assert_eq!(last_lines(path, 3), Vec::<String>::new());
        std::fs::write(path, "one\n\n\ttwo\n   \nthree\n").unwrap();
        assert_eq!(last_lines(path, 2), ["        two", "three"]);
        assert_eq!(last_lines(path, 9), ["one", "        two", "three"]);
        // more than is read: the lines at the end, whole
        let mut big = String::new();
        for i in 0..20_000 {
            big.push_str(&format!("line {i} of a file that goes on for a while\n"));
        }
        big.push_str("no newline at the end");
        std::fs::write(path, &big).unwrap();
        assert_eq!(
            last_lines(path, 2),
            [
                "line 19999 of a file that goes on for a while",
                "no newline at the end"
            ]
        );
        // (the 64 KiB read hold 1424 of those 46-byte lines whole, and the last)
        assert_eq!(last_lines(path, 5000).len(), 1425);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reloads_only_when_changed() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-logs-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stderr.txt");
        let path_s = path.to_str().unwrap();
        let mut l = Loaded::default();
        assert!(l.load(path_s));
        assert!(!l.exists);
        assert!(!l.load(path_s));
        std::fs::write(&path, "one\ntwo\n").unwrap();
        assert!(l.load(path_s));
        assert_eq!(l.lines, ["one", "two"]);
        assert!(!l.load(path_s));
        assert_eq!(matches(&l.lines, "TW"), [1]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
