//! `ugc-wdl tui` on real runs (with the local backend), drawn with its
//! hidden `--snapshot` option, which presses keys and prints one screen.

#![cfg(feature = "tui")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const SCATTER: &str = r#"
version 1.0

workflow w {
  input {
    Int fail = 1
    Int nap = 0
  }
  scatter (i in range(3)) {
    call t { input: i = i, fail = fail, nap = nap }
  }
  call gather { input: xs = t.out }
}

task t {
  input {
    Int i
    Int fail
    Int nap
  }
  command <<<
    echo "shard ~{i} says hello" >&2
    sleep ~{nap}
    [ ~{i} -ne ~{fail} ] || exit 3
    echo ~{i}
  >>>
  output {
    Int out = read_int(stdout())
  }
}

task gather {
  input {
    Array[Int] xs
  }
  command <<<
    echo ~{sep=" " xs}
  >>>
  output {
    String all = read_string(stdout())
  }
}
"#;

fn scratch_dir(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("tui-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in files {
        std::fs::write(dir.join(name), text).unwrap();
    }
    dir
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"));
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "local")
        .current_dir(dir)
        .args(args);
    cmd
}

fn output(dir: &Path, args: &[&str]) -> Output {
    command(dir, args).output().unwrap()
}

/// The screen after pressing `keys`.
fn snapshot(dir: &Path, run: &str, keys: &str) -> String {
    let out = output(
        dir,
        &[
            "tui",
            run,
            "--no-color",
            "--snapshot",
            "110x30",
            "--keys",
            keys,
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn line_with<'a>(text: &'a str, needle: &str) -> &'a str {
    text.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in\n{text}"))
}

/// Wait for a file to contain some text.
fn wait_for(path: &Path, text: &str) {
    let start = Instant::now();
    while !std::fs::read_to_string(path).is_ok_and(|t| t.contains(text)) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{} never had {text:?}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait(child: &mut Child) -> Option<i32> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if start.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            panic!("the run didn't end");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_failed_run_opens_on_its_failure() {
    // (without fail_fast, and with a slot for each shard, so the other shards
    // all start and finish, whichever ends first and however many CPUs there are)
    let dir = scratch_dir(
        "failed",
        &[
            ("w.wdl", SCATTER),
            (
                "w.cfg",
                "[scheduler]\nfail_fast = false\ntask_concurrency = 3\n",
            ),
        ],
    );
    let out = output(&dir, &["run", "w.wdl", "--cfg", "w.cfg"]);
    assert_eq!(out.status.code(), Some(3));
    // (the latest run, _LAST, by default)
    let s = snapshot(&dir, ".", "");
    assert!(
        line_with(&s, "Runner").contains("failed · CommandFailed"),
        "{s}"
    );
    assert!(line_with(&s, "Filter").contains("failed"), "{s}");
    let failed = line_with(&s, "t-1");
    assert!(
        failed.contains("FAILED") && failed.contains("CommandFailed"),
        "{s}"
    );
    assert!(!s.contains("t-0") && !s.contains("t-2"), "{s}");
    // Esc shows them all, the scatter folded
    let s = snapshot(&dir, ".", "<Esc>");
    assert!(line_with(&s, "▸ t ×3").contains("1 fail"), "{s}");
    // its details, and its log
    let s = snapshot(&dir, ".", "<Enter>");
    assert!(s.contains("shard 1 says hello"), "{s}");
    assert!(s.contains("--task t -i"), "{s}");
    let s = snapshot(&dir, ".", "l");
    assert!(
        line_with(&s, "stderr.txt │ stdout.txt").contains("task.log"),
        "{s}"
    );
    assert!(line_with(&s, "shard 1 says hello").starts_with("│ "), "{s}");
    // the run's configuration, and where each value came from
    let s = snapshot(&dir, ".", "5/container_backend<Enter>");
    assert!(
        line_with(&s, "local  (was docker)").contains("MINIWDL__SCHEDULER__CONTAINER_BACKEND"),
        "{s}"
    );
    let s = snapshot(&dir, ".", "5/fail_fast<Enter>");
    assert!(line_with(&s, "│ scheduler").contains("w.cfg"), "{s}");
    // with colours, the same screen with ANSI escapes (the website's screenshots)
    let out = output(&dir, &["tui", ".", "--snapshot", "110x30"]);
    assert!(out.status.success());
    let coloured = String::from_utf8(out.stdout).unwrap();
    assert!(coloured.contains("\x1b[0;"), "{coloured}");
    // (the progress bar uses other characters without colours)
    let plain = strip_ansi(&coloured);
    let s = snapshot(&dir, ".", "");
    assert_eq!(line_with(&plain, "t-1").trim_end(), line_with(&s, "t-1"));
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[test]
fn a_finished_run_with_the_plan() {
    let dir = scratch_dir("done", &[("w.wdl", SCATTER)]);
    let out = output(&dir, &["run", "w.wdl", "fail=-1"]);
    assert!(out.status.success());
    let s = snapshot(&dir, "_LAST", "<Space>");
    assert!(line_with(&s, "Runner").contains("done"), "{s}");
    assert!(line_with(&s, "] 4/4").contains("100%"), "{s}");
    let rows: Vec<&str> = s.lines().filter(|l| l.contains("DONE")).collect();
    // the 3 shards (unfolded) and gather, in the workflow's order
    assert_eq!(rows.len(), 4, "{s}");
    assert!(rows[0].contains("  t-0"), "{s}");
    assert!(rows[3].contains("gather"), "{s}");
    // the Runs pane lists it
    let s = snapshot(&dir, "_LAST", "4");
    assert!(line_with(&s, "_LAST").contains("done"), "{s}");
}

#[test]
fn cancelling_a_call_from_the_viewer() {
    let dir = scratch_dir("cancel", &[("w.wdl", SCATTER)]);
    let mut run = command(&dir, &["run", "w.wdl", "fail=-1", "nap=30"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let events = dir.join("_LAST/.ugc/events.jsonl");
    wait_for(&events, "\"state\": \"RUNNING\"");
    // Ctrl+D on the scatter's row, then yes
    let s = snapshot(&dir, "_LAST", "<C-d>y");
    assert!(s.contains("asked the runner to cancel 3 calls"), "{s}");
    assert_eq!(wait(&mut run), Some(2));
    let s = snapshot(&dir, "_LAST", "<Esc>");
    assert!(
        line_with(&s, "Runner").contains("failed · Terminated"),
        "{s}"
    );
    assert!(line_with(&s, "t ×3").contains("3 cancelled"), "{s}");
}

#[test]
fn without_a_terminal() {
    let dir = scratch_dir("terminal", &[("w.wdl", SCATTER)]);
    let out = output(&dir, &["tui"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no _LAST run"));
    let out = output(&dir, &["run", "w.wdl", "--tui"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--tui needs a terminal"));
    // (and nothing ran)
    assert!(!dir.join("_LAST").exists());
}
