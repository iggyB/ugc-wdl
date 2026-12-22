//! `ugc-wdl run` with the local backend (commands run on this host, without
//! containers), so these tests need no Docker. How runs compare with miniwdl's is
//! checked with Docker, by the comparisons that are made before a release.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn scratch_dir(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("run-{name}"));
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
        .arg("run")
        .args(args);
    cmd
}

fn run(dir: &Path, args: &[&str]) -> Output {
    command(dir, args).output().unwrap()
}

fn start(dir: &Path, args: &[&str]) -> Child {
    command(dir, args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path.as_ref())
        .unwrap_or_else(|e| panic!("{}: {e}", path.as_ref().display()))
}

/// The one run directory in `parent`.
fn run_dir(parent: &Path) -> PathBuf {
    let dirs: Vec<PathBuf> = std::fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir() && !p.ends_with("_LAST"))
        .collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    dirs.into_iter().next().unwrap()
}

/// Wait for a path to exist.
fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait for a child to exit, killing it after a while.
fn wait(child: &mut Child) -> Option<i32> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if start.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            panic!("still running");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

const SCATTER: &str = r#"version 1.1

workflow w {
  input {
    Array[String] names
  }
  scatter (name in names) {
    call hello { input: who = name }
  }
  output {
    Array[String] greetings = hello.greeting
    Array[File] files = hello.file
  }
}

task hello {
  input {
    String who
  }
  command <<<
    echo "hello ~{who}" | tee greeting.txt
  >>>
  output {
    String greeting = read_string(stdout())
    File file = "greeting.txt"
  }
}
"#;

#[test]
fn workflow_outputs_and_run_directory() {
    let dir = scratch_dir("scatter", &[("w.wdl", SCATTER)]);
    let out = run(&dir, &["w.wdl", "names=a", "names=b", "--dir", "runs"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let rd = run_dir(&dir.join("runs"));
    let rd_s = rd.to_str().unwrap();
    assert_eq!(
        stdout,
        format!(
            r#"{{
  "dir": "{rd_s}",
  "outputs": {{
    "w.files": [
      "{rd_s}/out/files/0/greeting.txt",
      "{rd_s}/out/files/1/greeting.txt"
    ],
    "w.greetings": [
      "hello a",
      "hello b"
    ]
  }}
}}
"#
        )
    );
    assert_eq!(read(rd.join("out/files/1/greeting.txt")), "hello b\n");
    for f in [
        "workflow.log",
        "inputs.json",
        "outputs.json",
        "rerun",
        "wdl/w.wdl",
        "call-hello-0-a/task.log",
        "call-hello-0-a/command",
        "call-hello-0-a/stdout.txt",
        "call-hello-1-b/work/greeting.txt",
        "call-hello-1-b/outputs.json",
    ] {
        assert!(rd.join(f).exists(), "{f}");
    }
    assert_eq!(
        std::fs::read_link(dir.join("runs/_LAST")).unwrap(),
        rd.file_name().unwrap()
    );
    let events = read(rd.join(".ugc/events.jsonl"));
    let first = events.lines().next().unwrap();
    assert!(first.contains(r#""kind": "run_start""#), "{first}");
    let last = events.lines().last().unwrap();
    assert!(
        last.contains(r#""kind": "run_finished", "state": "DONE""#),
        "{last}"
    );
    assert_eq!(events.matches(r#""state": "DONE""#).count(), 3);
}

const FAIL: &str = r#"version 1.1

task fail {
  command <<<
    echo oops >&2
    exit 3
  >>>
  runtime {
    maxRetries: 1
  }
}
"#;

#[test]
fn failed_command_exit_status_and_error_json() {
    let dir = scratch_dir("fail", &[("fail.wdl", FAIL)]);
    let out = run(&dir, &["fail.wdl", "--dir", "runs", "-o", "out.json"]);
    assert_eq!(out.status.code(), Some(3));
    let rd = run_dir(&dir.join("runs"));
    let rd_s = rd.to_str().unwrap();
    let error = read(dir.join("out.json"));
    assert!(error.contains(r#""error": "RunFailed""#), "{error}");
    assert!(error.contains(r#""error": "CommandFailed""#), "{error}");
    assert!(error.contains(r#""exit_status": 3"#), "{error}");
    // the second attempt's standard error
    assert!(
        error.contains(&format!(r#""stderr_file": "{rd_s}/stderr2.txt""#)),
        "{error}"
    );
    assert_eq!(read(rd.join("stderr.txt")), "oops\n");
    assert_eq!(read(rd.join("stderr2.txt")), "oops\n");
    let events = read(rd.join(".ugc/events.jsonl"));
    assert!(events.contains(r#""state": "RETRYING""#), "{events}");
    assert!(events.contains(r#""state": "FAILED""#), "{events}");
}

const SLEEP: &str = r#"version 1.1

workflow w {
  scatter (i in [1, 2]) {
    call sleep
  }
}

task sleep {
  command <<<
    touch started
    sleep 30
  >>>
  runtime {
    maxRetries: 2
  }
}
"#;

#[test]
fn cancel_request_for_a_call() {
    let dir = scratch_dir("cancel", &[("w.wdl", SLEEP)]);
    let mut child = start(&dir, &["w.wdl", "--dir", "runs", "-o", "out.json"]);
    wait_for(&dir.join("runs/_LAST/call-sleep-0-1/work/started"));
    let rd = run_dir(&dir.join("runs"));
    std::fs::write(
        rd.join(".ugc/control/1.json"),
        r#"{"action": "cancel", "call": "call-sleep-0-1"}"#,
    )
    .unwrap();
    assert_eq!(wait(&mut child), Some(2));
    assert!(rd.join(".ugc/control/done/1.json").exists());
    let events = read(rd.join(".ugc/events.jsonl"));
    // the call cancelled isn't retried, and the workflow stops the other
    assert!(!events.contains("RETRYING"), "{events}");
    assert_eq!(events.matches(r#""state": "CANCELLED""#).count(), 2);
    assert!(read(dir.join("out.json")).contains(r#""error": "Terminated""#));
}

/// With `fail_fast` off, the tasks still running when the workflow fails go
/// on, and what they log goes on reaching the workflow's log (which is where
/// a tool watching the run reads how each task ended).
#[test]
fn the_workflow_log_after_a_failure() {
    let wdl = "version 1.0
workflow w {
  call bad
  call slow
}
task bad {
  command <<<
    exit 4
  >>>
}
task slow {
  command <<<
    sleep 1
  >>>
}
";
    let dir = scratch_dir("log-after-failure", &[("w.wdl", wdl)]);
    let out = command(&dir, &["w.wdl", "--dir", "runs", "--log-json"])
        .env("MINIWDL__SCHEDULER__FAIL_FAST", "false")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let rd = run_dir(&dir.join("runs"));
    for (file, done) in [
        ("workflow.log", "wdl.w:w.t:call-slow NOTICE done"),
        (
            "workflow.log.json",
            r#""source": "wdl.w:w.t:call-slow", "level": "NOTICE", "levelno": 25, "message": "done""#,
        ),
    ] {
        let log = read(rd.join(file));
        let failed = log
            .find("call failure propagating")
            .unwrap_or_else(|| panic!("{log}"));
        let finished = log.find(done).unwrap_or_else(|| panic!("{log}"));
        assert!(failed < finished, "{log}");
    }
}

#[test]
fn interrupt() {
    let dir = scratch_dir("interrupt", &[("w.wdl", SLEEP)]);
    let mut child = start(&dir, &["w.wdl", "--dir", "runs", "-o", "out.json"]);
    wait_for(&dir.join("runs/_LAST/call-sleep-1-2/work/started"));
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(wait(&mut child), Some(2));
    let rd = run_dir(&dir.join("runs"));
    let log = read(rd.join("workflow.log"));
    assert!(log.contains("aborting workflow :: signal: 2"), "{log}");
    let events = read(rd.join(".ugc/events.jsonl"));
    assert!(
        events.contains(r#""kind": "run_finished", "state": "CANCELLED""#),
        "{events}"
    );
}

/// `run` with the call cache on, storing entries in `dir/cache`.
/// What a cancelled command started and left ignoring SIGTERM doesn't outlive
/// the run: here with a second Ctrl-C, which doesn't wait the ten seconds a
/// first one gives.
#[test]
fn interrupt_twice() {
    let wdl = r#"version 1.1
task stubborn {
  command <<<
    (trap '' TERM; echo $BASHPID > ../child.pid; sleep 300) &
    while [ ! -s ../child.pid ]; do sleep 0.05; done
    touch started
    wait
  >>>
}
"#;
    let dir = scratch_dir("interrupt-twice", &[("t.wdl", wdl)]);
    let mut child = command(&dir, &["t.wdl", "--dir", "runs"])
        .env("MINIWDL__TASK_RUNTIME__COMMAND_SHELL", "/bin/bash")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&dir.join("runs/_LAST/work/started"));
    let stubborn = read(dir.join("runs/_LAST/child.pid")).trim().to_string();
    let alive = |pid: &str| Path::new("/proc").join(pid).exists();
    assert!(alive(&stubborn));
    let interrupt = || {
        let status = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    };
    let start = Instant::now();
    interrupt();
    std::thread::sleep(Duration::from_millis(300));
    interrupt();
    assert_eq!(wait(&mut child), Some(2));
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    // (the kill is sent before the runner exits, but takes a moment)
    let gone = Instant::now();
    while alive(&stubborn) && gone.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!alive(&stubborn));
}

fn run_cached(dir: &Path, args: &[&str]) -> Output {
    command(dir, args)
        .env("MINIWDL__CALL_CACHE__PUT", "true")
        .env("MINIWDL__CALL_CACHE__GET", "true")
        .env("MINIWDL__CALL_CACHE__DIR", dir.join("cache"))
        .output()
        .unwrap()
}

fn cache_entries(dir: &Path) -> Vec<String> {
    let mut entries: Vec<String> = Vec::new();
    let mut stack = vec![dir.join("cache")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p.strip_prefix(dir.join("cache")).unwrap();
                entries.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    entries.sort();
    entries
}

#[test]
fn call_cache() {
    let dir = scratch_dir("cache", &[("w.wdl", SCATTER)]);
    let args = |d| vec!["w.wdl", "names=a", "names=b", "--dir", d];

    // the first run stores the workflow's and each task's outputs
    let out = run_cached(&dir, &args("runs1/."));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let entries = cache_entries(&dir);
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert_eq!(
        entries.iter().filter(|e| e.starts_with("hello/")).count(),
        2
    );
    assert!(entries.iter().any(|e| e.starts_with("w/")), "{entries:?}");

    // the same again reuses the workflow's outputs
    let out = run_cached(&dir, &args("runs2/."));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("miniwdl-run.CallCache NOTICE call cache hit"),
        "{stderr}"
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let runs1 = dir.join("runs1");
    assert!(
        stdout.contains(&format!("{}/out/files/0/greeting.txt", runs1.display())),
        "{stdout}"
    );
    assert!(read(dir.join("runs2/workflow.log")).contains("NOTICE done (cached)"));
    assert!(!dir.join("runs2/call-hello-0-a").exists());
    assert_eq!(
        read(dir.join("runs2/out/files/1/greeting.txt")),
        "hello b\n"
    );
    let events = read(dir.join("runs2/.ugc/events.jsonl"));
    assert!(
        events.contains(r#""state": "DONE", "cached": true"#),
        "{events}"
    );

    // a changed workflow runs, reusing the tasks' outputs
    let changed = SCATTER.replace(
        "Array[File] files = hello.file",
        "Array[File] files = hello.file\n    Int n = length(names)",
    );
    std::fs::write(dir.join("w.wdl"), &changed).unwrap();
    let out = run_cached(&dir, &args("runs3/."));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr.matches("call cache hit").count(), 2, "{stderr}");
    let events = read(dir.join("runs3/.ugc/events.jsonl"));
    assert_eq!(
        events.matches(r#""state": "CACHED""#).count(),
        2,
        "{events}"
    );
    assert!(!dir.join("runs3/call-hello-0-a/work").exists());

    // an entry whose output file has changed since isn't used, and is replaced
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(runs1.join("call-hello-0-a/work/greeting.txt"), "changed\n").unwrap();
    std::fs::write(dir.join("w.wdl"), changed.replace("length(names)", "1")).unwrap();
    let out = run_cached(&dir, &args("runs4/."));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("cache entry invalid due to deleted or modified file/directory"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("call cache hit").count(), 2, "{stderr}");
    assert!(dir.join("runs4/call-hello-0-a/work/greeting.txt").exists());
    assert!(!dir.join("runs4/call-hello-1-b/work").exists());
    assert_eq!(
        read(dir.join("runs4/out/files/0/greeting.txt")),
        "hello a\n"
    );

    // --no-cache doesn't look in the cache
    let out = run_cached(&dir, &[&args("runs5/.")[..], &["--no-cache"]].concat());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("call cache hit"), "{stderr}");
}

const INPUTS: &str = r#"version 1.1

struct S {
  Int x
  String? y
}

workflow w {
  input {
    String s
    Array[S] structs = []
    Map[String, Float] m = {"a": 1}
    Int n = (1 + 2) * 3 - 2
    Int k = length(range(1 + 1))
  }
  call t
  output {
    String out = s
    Array[S] out_structs = structs
    Map[String, Float] out_m = m
    Int out_n = n
  }
}

task t {
  input {
    String msg = "hi ~{1}"
  }
  command <<< >>>
}
"#;

const CLAIMED: &str = r#"version 1.0
workflow w {
  input {
    String tally
    Boolean fail_first = false
    Boolean fail_all = false
  }
  call slow { input: tally = tally, fail_first = fail_first, fail_all = fail_all }
  output {
    String said = slow.said
  }
}
task slow {
  input {
    String tally
    Boolean fail_first
    Boolean fail_all
  }
  command <<<
    echo run >> "~{tally}"
    sleep 2
    if [ "~{fail_first}" = "true" ] && [ "$(wc -l < "~{tally}")" -eq 1 ]; then exit 7; fi
    if [ "~{fail_all}" = "true" ]; then exit 7; fi
    echo done
  >>>
  output {
    String said = read_string(stdout())
  }
}
"#;

fn start_claiming(dir: &Path, args: &[&str]) -> Child {
    command(dir, args)
        .env("MINIWDL__CALL_CACHE__PUT", "true")
        .env("MINIWDL__CALL_CACHE__GET", "true")
        .env("MINIWDL__CALL_CACHE__CLAIM", "true")
        .env("MINIWDL__CALL_CACHE__DIR", dir.join("cache"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// `[call_cache] claim`: of two runs started together, one computes a call
/// they share and the other waits for its result.
#[test]
fn call_cache_claims() {
    let dir = scratch_dir("claims", &[("w.wdl", CLAIMED)]);
    let tally = dir.join("tally.txt");
    let tally_arg = format!("tally={}", tally.display());
    let mut a = start_claiming(&dir, &["w.wdl", &tally_arg, "--dir", "a/."]);
    let mut b = start_claiming(&dir, &["w.wdl", &tally_arg, "--dir", "b/."]);
    assert_eq!(wait(&mut a), Some(0));
    assert_eq!(wait(&mut b), Some(0));
    // the command ran once
    assert_eq!(read(&tally), "run\n");
    let logs = [
        read(dir.join("a/workflow.log")),
        read(dir.join("b/workflow.log")),
    ];
    let waited: Vec<bool> = logs
        .iter()
        .map(|l| l.contains("call cache: waiting for the run that is computing this call"))
        .collect();
    assert!(waited[0] != waited[1], "{logs:?}");
    let waiter = &logs[usize::from(waited[1])];
    assert!(waiter.contains("holder: \""), "{waiter}");
    assert!(waiter.contains("NOTICE done (cached)"), "{waiter}");
    // the one that waits says so to whoever watches it, and the other doesn't
    let events = |run: &str| read(dir.join(run).join(".ugc/events.jsonl"));
    let (waiter, holder) = if waited[1] { ("b", "a") } else { ("a", "b") };
    let waiting = r#""state": "PENDING", "reason": "another run is computing it""#;
    assert!(events(waiter).contains(waiting), "{}", events(waiter));
    assert!(!events(holder).contains(waiting), "{}", events(holder));
    for run in ["a", "b"] {
        assert!(read(dir.join(run).join("outputs.json")).contains("\"w.said\": \"done\""));
    }
    // no claim is left behind
    let entries = cache_entries(&dir);
    assert!(entries.iter().all(|e| e.ends_with(".json")), "{entries:?}");
    assert!(
        entries.iter().any(|e| e.starts_with("slow/")),
        "{entries:?}"
    );

    // without the option each computes, as miniwdl's runs do
    let dir = scratch_dir("claims-off", &[("w.wdl", CLAIMED)]);
    let tally = dir.join("tally.txt");
    let tally_arg = format!("tally={}", tally.display());
    let off = |d: &str| {
        command(&dir, &["w.wdl", &tally_arg, "--dir", d])
            .env("MINIWDL__CALL_CACHE__PUT", "true")
            .env("MINIWDL__CALL_CACHE__GET", "true")
            .env("MINIWDL__CALL_CACHE__DIR", dir.join("cache"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let (mut a, mut b) = (off("a/."), off("b/."));
    assert_eq!(wait(&mut a), Some(0));
    assert_eq!(wait(&mut b), Some(0));
    assert_eq!(read(&tally), "run\nrun\n");
}

/// A run that waits for a claim takes the call up itself when the holder's
/// task fails.
#[test]
fn call_cache_claim_of_a_task_that_fails() {
    let dir = scratch_dir("claims-fail", &[("w.wdl", CLAIMED)]);
    let tally = dir.join("tally.txt");
    let tally_arg = format!("tally={}", tally.display());
    let args = |d| vec!["w.wdl", tally_arg.as_str(), "fail_first=true", "--dir", d];
    let mut a = start_claiming(&dir, &args("a/."));
    let mut b = start_claiming(&dir, &args("b/."));
    let codes = [wait(&mut a), wait(&mut b)];
    // the first to run the command fails with its status, the other then runs it and succeeds
    assert!(
        codes == [Some(7), Some(0)] || codes == [Some(0), Some(7)],
        "{codes:?}"
    );
    assert_eq!(read(&tally), "run\nrun\n");
    let ok = if codes[0] == Some(0) { "a" } else { "b" };
    let log = read(dir.join(ok).join("workflow.log"));
    assert!(
        log.contains("call cache: waiting for the run that is computing this call"),
        "{log}"
    );
    assert!(!log.contains("done (cached)"), "{log}");
    assert!(
        log.contains("call cache: the task of the run that was computing this call failed"),
        "{log}"
    );
    // it stops saying that it waits for another run
    let events = read(dir.join(ok).join(".ugc/events.jsonl"));
    let pending: Vec<&str> = events
        .lines()
        .filter(|l| l.contains(r#""state": "PENDING""#))
        .collect();
    assert!(
        pending[0].contains("another run is computing it"),
        "{pending:?}"
    );
    assert!(pending[1].contains(r#""reason": """#), "{pending:?}");
    // neither the claim nor the note of the failure is left behind
    let entries = cache_entries(&dir);
    assert!(entries.iter().all(|e| e.ends_with(".json")), "{entries:?}");
}

/// A call that fails is tried by all the runs that waited for it at once,
/// not by one after another: none of them waits a second time.
#[test]
fn call_cache_claim_of_a_task_that_fails_for_all() {
    let dir = scratch_dir("claims-fail-all", &[("w.wdl", CLAIMED)]);
    let tally = dir.join("tally.txt");
    let tally_arg = format!("tally={}", tally.display());
    let runs = ["a", "b", "c", "d"];
    let mut started: Vec<Child> = runs
        .iter()
        .map(|r| {
            let d = format!("{r}/.");
            start_claiming(&dir, &["w.wdl", &tally_arg, "fail_all=true", "--dir", &d])
        })
        .collect();
    for child in &mut started {
        assert_eq!(wait(child), Some(7));
    }
    assert_eq!(read(&tally), "run\n".repeat(4));
    let logs: Vec<String> = runs
        .iter()
        .map(|r| read(dir.join(r).join("workflow.log")))
        .collect();
    let waits = |l: &String| l.matches("call cache: waiting for the run").count();
    assert!(logs.iter().all(|l| waits(l) <= 1), "{logs:?}");
    assert_eq!(logs.iter().map(waits).sum::<usize>(), 3, "{logs:?}");
    // no claim is left, and of the call only the note of the last failure
    // (which a result stored for it removes, as in the test above)
    let entries = cache_entries(&dir);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(entries[0].ends_with(".failed"), "{entries:?}");
}

#[test]
fn yaml_inputs() {
    let dir = scratch_dir(
        "yaml_inputs",
        &[
            ("w.wdl", INPUTS),
            (
                "in.yaml",
                "# YAML, as miniwdl reads input files\n\
                 w.s: &s hello\n\
                 '#comment': ignored\n\
                 w.structs:\n  - {x: 0x10, y: *s}\n  - x: 2\n\
                 w.m: {b: 1_000}\n",
            ),
        ],
    );
    let out = run(
        &dir,
        &["w.wdl", "-i", "in.yaml", "-o", "out.json", "--dir", "runs"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(
        read(dir.join("out.json"))
            .split("\"outputs\": ")
            .nth(1)
            .unwrap(),
        r#"{
    "w.out": "hello",
    "w.out_m": {
      "b": 1000.0
    },
    "w.out_n": 7,
    "w.out_structs": [
      {
        "x": 16,
        "y": "hello"
      },
      {
        "x": 2,
        "y": null
      }
    ]
  }
}
"#
    );

    // errors are miniwdl's
    std::fs::write(dir.join("bad.yaml"), "w.s: x\nw.structs: [{x: [1]}]\n").unwrap();
    let out = run(&dir, &["w.wdl", "-i", "bad.yaml", "--error-json"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        r#"{
  "error": "InputError",
  "message": "check JSON input; couldn't initialize struct S Int x from [1] (in w.structs)"
}
"#
    );
    std::fs::write(dir.join("bad.yaml"), "w.s: [x\n").unwrap();
    let out = run(&dir, &["w.wdl", "-i", "bad.yaml", "--error-json"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains(r#""error": "ParserError""#), "{stdout}");
    assert!(stdout.contains("while parsing a flow sequence"), "{stdout}");
}

#[test]
fn input_help() {
    let dir = scratch_dir("input_help", &[("w.wdl", INPUTS)]);
    let out = run(&dir, &["w.wdl"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    // (after any log lines)
    let help = &stderr[stderr.find("w (w.wdl)").unwrap()..];
    assert_eq!(
        help,
        r#"w (w.wdl)
---------

required inputs:
  String s

optional inputs:
  Array[S] structs = []
  Map[String,Float] m = {"a": 1}
  Int n = (1 + 2) * 3 - 2
  Int k = length(range((1 + 1)))
  String t.msg = "hi ~{1}"

outputs:
  String out
  Array[S] out_structs
  Map[String,Float] out_m
  Int out_n

missing required inputs for w: s

"#
    );
}

#[test]
fn input_template() {
    let dir = scratch_dir("input_template", &[("w.wdl", INPUTS)]);
    let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .current_dir(&dir)
        .args(["input-template", "w.wdl"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "{\n  \"w.s\": \"String\"\n}\n"
    );
}

/// `input-template --describe`: every input, those the calls leave open
/// included (at any depth, under the calls' names), with what the document
/// that declares each says of it.
#[test]
fn input_template_describe() {
    let main = r#"version 1.0

import "lib.wdl"

workflow w {
  input {
    File reads
    Map[String, Int] sizes = {"a": 1}
  }
  call lib.inner as up { input: reads = reads }
  call lib.align
  output {
    File out = align.out
  }
  parameter_meta {
    reads: {help: "HiFi reads"}
  }
}
"#;
    let lib = r#"version 1.0

workflow inner {
  input {
    File reads
    Int depth = 30
  }
  scatter (i in range(2)) {
    if (i > 0) {
      call align as second { input: reads = reads }
    }
  }
  output {
    Array[File?] outs = second.out
  }
  parameter_meta {
    depth: "target depth"
  }
}

task align {
  input {
    File reads
    Int threads = 4
    Float frac = 0.5 * threads
  }
  command <<<
    echo ~{threads} ~{frac}
  >>>
  output {
    File out = stdout()
  }
  parameter_meta {
    threads: {description: "threads to use", choices: [4, 8]}
  }
}
"#;
    let dir = scratch_dir("describe", &[("w.wdl", main), ("lib.wdl", lib)]);
    let describe = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
            .current_dir(&dir)
            .args(["input-template", "--describe"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let input = |name: &str, ty: &str, required: bool, default: Option<&str>| serde_json::json!({"name": name, "type": ty, "required": required, "default": default});

    let w = describe(&["--no-namespace", "w.wdl"]);
    assert_eq!(w["name"], "w");
    assert_eq!(w["kind"], "workflow");
    let listed: Vec<serde_json::Value> = w["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            let mut i = i.clone();
            i.as_object_mut().unwrap().remove("parameter_meta");
            i
        })
        .collect();
    assert_eq!(
        listed,
        [
            input("reads", "File", true, None),
            input("sizes", "Map[String,Int]", false, Some("{\"a\": 1}")),
            input("up.depth", "Int", false, Some("30")),
            input("up.second.threads", "Int", false, Some("4")),
            input("up.second.frac", "Float", false, Some("0.5 * threads")),
            input("align.reads", "File", true, None),
            input("align.threads", "Int", false, Some("4")),
            input("align.frac", "Float", false, Some("0.5 * threads")),
        ]
    );
    let meta = |name: &str| {
        let inputs = w["inputs"].as_array().unwrap();
        inputs.iter().find(|i| i["name"] == name).unwrap()["parameter_meta"].clone()
    };
    assert_eq!(meta("reads"), serde_json::json!({"help": "HiFi reads"}));
    assert_eq!(meta("sizes"), serde_json::Value::Null);
    assert_eq!(meta("up.depth"), "target depth");
    assert_eq!(
        meta("up.second.threads"),
        serde_json::json!({"description": "threads to use", "choices": [4, 8]})
    );
    assert_eq!(meta("align.threads"), meta("up.second.threads"));
    assert_eq!(
        w["outputs"],
        serde_json::json!([{"name": "out", "type": "File"}])
    );

    // with the workflow's name, as the keys of an input file have it
    let named = describe(&["w.wdl"]);
    assert_eq!(named["inputs"][3]["name"], "w.up.second.threads");
    assert_eq!(named["outputs"][0]["name"], "w.out");

    // and a task
    let task = describe(&["--task", "align", "lib.wdl"]);
    assert_eq!(task["kind"], "task");
    assert_eq!(task["inputs"][0], {
        let mut reads = input("reads", "File", true, None);
        reads["parameter_meta"] = serde_json::Value::Null;
        reads
    });
}

#[test]
fn wdl_1_2_paths_relative_to_the_source() {
    // a WDL 1.1 workflow calling a 1.2 task, whose default input is a file
    // next to the task's document
    let dir = scratch_dir(
        "v1_2",
        &[(
            "main.wdl",
            "version 1.1\nimport \"lib/lib.wdl\"\nworkflow w {\n  call lib.count\n  \
             output {\n    Int n = count.n\n  }\n}\n",
        )],
    );
    std::fs::create_dir(dir.join("lib")).unwrap();
    std::fs::write(
        dir.join("lib/lib.wdl"),
        "version 1.2\ntask count {\n  input {\n    File data = \"data.txt\"\n  }\n  \
         command <<<\n    wc -l < \"~{data}\"\n  >>>\n  output {\n    \
         Int n = read_int(stdout())\n  }\n}\n",
    )
    .unwrap();
    std::fs::write(dir.join("lib/data.txt"), "one\ntwo\n").unwrap();
    let outputs = |out: &Output| -> String {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        String::from_utf8(out.stdout.clone()).unwrap()
    };

    let out = run_cached(&dir, &["main.wdl", "--dir", "runs1/."]);
    assert!(outputs(&out).contains(r#""w.n": 2"#));
    // the call cache entries of the task and the workflow both depend on it
    let data = dir.join("lib/data.txt").display().to_string();
    let entries = cache_entries(&dir);
    assert_eq!(entries.len(), 2, "{entries:?}");
    for e in &entries {
        let entry = read(dir.join("cache").join(e));
        assert!(
            entry.contains(&format!("\"additionalPaths\": [\n    \"{data}\"\n  ]")),
            "{entry}"
        );
    }

    // the same again is found in the cache, until the file changes
    let out = run_cached(&dir, &["main.wdl", "--dir", "runs2/."]);
    assert!(outputs(&out).contains(r#""w.n": 2"#));
    assert!(read(dir.join("runs2/workflow.log")).contains("NOTICE done (cached)"));
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(dir.join("lib/data.txt"), "one\ntwo\nthree\n").unwrap();
    let out = run_cached(&dir, &["main.wdl", "--dir", "runs3/."]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(outputs(&out).contains(r#""w.n": 3"#));
    assert!(
        stderr.contains("cache entry invalid due to deleted or modified additional path"),
        "{stderr}"
    );
}

const GATHER: &str = "version 1.0
task count { input { File f } command { wc -l < ~{f} } output { Int n = read_int(stdout()) } }
task sum { input { Array[Int] ns } command { echo $((~{sep=\"+\" ns})) } output { Int total = read_int(stdout()) } }
workflow w {
  input { Array[File] files }
  scatter (f in files) { call count { input: f = f } }
  call sum { input: ns = count.n }
  output { Int total = sum.total }
}
";

/// Names, variables and arguments that aren't UTF-8: a command may leave any
/// file in its directory and the environment may hold anything, but an
/// argument has to be usable as given.
#[test]
fn bytes_that_are_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let wdl = r#"version 1.1
task t {
  command <<<
    touch "$(printf 'caf\351.txt')"
    mkdir "$(printf 'd\377')" && touch "$(printf 'd\377/x')"
    echo ok
  >>>
  output {
    String out = read_string(stdout())
  }
}
"#;
    let dir = scratch_dir("bytes", &[("t.wdl", wdl)]);
    let odd = std::ffi::OsStr::from_bytes(b"x\xff");
    let out = command(&dir, &["t.wdl", "--dir", "runs"])
        .env("ODD", odd)
        .env(odd, "odd")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).contains(r#""t.out": "ok""#));
    let made = run_dir(&dir.join("runs"))
        .join("work")
        .join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt"));
    assert!(made.exists());

    let out = command(&dir, &["t.wdl", "--dir"])
        .arg(odd)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("arguments have to be UTF-8, which this one isn't: x\u{fffd}"),
        "{stderr}"
    );
    assert!(!dir.join(odd).exists());
}

/// Files whose names aren't UTF-8 are fine inside a Directory output (also
/// when it's linked file by file), where they're checked like any others; a
/// path in a WDL value is text, so `glob()` can't return one, and says so
/// instead of leaving it out.
#[test]
fn file_names_that_are_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let wdl = |command: &str, output: &str| {
        format!(
            "version 1.2\ntask t {{\n  command <<<\n{command}\n  >>>\n  output {{\n    {output}\n  }}\n}}\n"
        )
    };
    let directory = wdl(
        "    mkdir -p d/sub\n    echo data > \"d/sub/$(printf 'b\\377.bin')\"",
        "Directory d = \"d\"",
    );
    let link = wdl(
        "    mkdir d\n    ln -s /etc/hostname \"d/$(printf 'l\\377nk')\"",
        "Directory d = \"d\"",
    );
    let globbed = wdl(
        "    echo data > ok.bin\n    echo data > \"$(printf 'b\\377.bin')\"",
        "Array[File] files = glob(\"*.bin\")",
    );
    let within = wdl(
        "    mkdir \"$(printf 'd\\377')\" && echo data > \"$(printf 'd\\377')/x.bin\"",
        "Array[File] files = glob(\"*/x.bin\")",
    );
    let dir = scratch_dir(
        "names",
        &[
            ("directory.wdl", &directory),
            ("link.wdl", &link),
            ("glob.wdl", &globbed),
            ("within.wdl", &within),
        ],
    );
    let odd = std::ffi::OsStr::from_bytes(b"b\xff.bin");

    // inside a Directory output, linked whole or file by file
    for (to, hardlinks) in [("links", "false"), ("hardlinks", "true")] {
        let out = command(&dir, &["directory.wdl", "--dir", to])
            .env("MINIWDL__FILE_IO__OUTPUT_HARDLINKS", hardlinks)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        let file = run_dir(&dir.join(to)).join("out/d/d/sub").join(odd);
        assert_eq!(std::fs::read(&file).unwrap(), b"data\n");
        if hardlinks == "true" {
            assert_eq!(std::fs::metadata(&file).unwrap().nlink(), 2);
        }
    }

    // a link out of the directory is refused whatever it's called
    let out = run(&dir, &["link.wdl", "--dir", "link", "--error-json"]);
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stdout);
    assert!(
        error.contains("Directory in output d contains unusable symlink"),
        "{error}"
    );

    // glob() says what it can't return, a file or a directory to look in
    for (document, path) in [
        ("glob.wdl", r"work/b\\xFF.bin"),
        ("within.wdl", r"work/d\\xFF"),
    ] {
        let out = run(&dir, &[document, "--dir", "glob", "--error-json"]);
        assert_eq!(out.status.code(), Some(2));
        let error = String::from_utf8_lossy(&out.stdout);
        assert!(
            error.contains("glob() matched a path that isn't UTF-8") && error.contains(path),
            "{error}"
        );
    }
}

const CHORES: &str = r#"version 1.2

workflow w {
  call flaky
  call dirs
  output {
    Int attempt = flaky.attempt
    Directory d = dirs.d
  }
}

task flaky {
  command <<<
    echo scratch > "$TMPDIR/scratch.txt"
    echo left > left.txt
    test ~{task.attempt} = 2
  >>>
  output {
    Int attempt = task.attempt
  }
  runtime {
    maxRetries: 2
  }
}

task dirs {
  command <<<
    mkdir -p out/sub && echo a > out/a.txt && echo b > out/sub/b.txt
  >>>
  output {
    Directory d = "out"
  }
}

task bad {
  command <<<
    echo left > left.txt
  >>>
  output {
    File missing = "nothing.txt"
  }
}
"#;

/// What's deleted and linked between a task's steps (its temporary directory,
/// its working directory before a retry and after it ends, the files of a
/// Directory output) is, as before it was done on threads of its own.
#[test]
fn chores_between_a_tasks_steps() {
    let dir = scratch_dir("chores", &[("w.wdl", CHORES)]);
    let configured = |args: &[&str]| {
        let mut cmd = command(&dir, args);
        cmd.env("MINIWDL__FILE_IO__DELETE_WORK", "always")
            .env("MINIWDL__FILE_IO__OUTPUT_HARDLINKS", "true")
            .env("MINIWDL__FILE_IO__MOUNT_TMPDIR", "true");
        cmd.output().unwrap()
    };
    let out = configured(&["w.wdl", "--verbose", "--dir", "ok", "-o", "out.json"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outputs: serde_json::Value = serde_json::from_str(&read(dir.join("out.json"))).unwrap();
    assert_eq!(outputs["outputs"]["w.attempt"], 2);
    let rd = run_dir(&dir.join("ok"));
    // each retry in a new working directory, with the one before deleted,
    // and the last once it's over (three attempts of one task, and one of
    // the other)
    let flaky = rd.join("call-flaky");
    assert_eq!(stderr.matches("failed task will be retried").count(), 2);
    assert_eq!(stderr.matches("deleting task temp directory").count(), 4);
    assert_eq!(stderr.matches("deleted task work artifacts").count(), 4);
    for work in ["work", "work2", "work3"] {
        assert!(!flaky.join(work).exists(), "{work}");
    }
    assert!(flaky.join("stdout3.txt").exists());
    // a Directory output linked file by file, so that it outlives the
    // working directory
    assert_eq!(read(rd.join("out/d/out/a.txt")), "a\n");
    assert_eq!(read(rd.join("out/d/out/sub/b.txt")), "b\n");
    assert!(!rd.join("call-dirs/work").exists());
    assert!(!rd.join("out/d/out/a.txt").is_symlink());

    // a task that fails has its working directory and its command's output
    // deleted, and then fails as it would
    let out = configured(&["w.wdl", "--task", "bad", "--dir", "bad", "--error-json"]);
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stdout);
    assert!(error.contains(r#""error": "OutputError""#), "{error}");
    let rd = run_dir(&dir.join("bad"));
    assert!(rd.join("error.json").exists());
    assert!(!rd.join("work").exists() && !rd.join("stdout.txt").exists());
}

/// With `[file_io] output_hardlinks`, an output on another file system than
/// the run directory (an input passed through, say) is linked symbolically,
/// with a warning, where a hard link can't be made. (miniwdl fails there.)
#[test]
fn outputs_on_another_file_system() {
    use std::os::unix::fs::MetadataExt;
    let wdl = "version 1.2
workflow w {
  input {
    File f
    Directory d
  }
  output {
    File same = f
    Directory tree = d
  }
}
";
    let dir = scratch_dir("crossdev", &[("w.wdl", wdl)]);
    let shm = Path::new("/dev/shm");
    let device = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    if device(shm).is_none() || device(shm) == device(&dir) {
        // (nowhere else to put a file)
        return;
    }
    let other = shm.join(format!("ugc-wdl-test-{}", std::process::id()));
    std::fs::create_dir_all(other.join("d/sub")).unwrap();
    for file in ["f.txt", "d/a.txt", "d/sub/b.txt"] {
        std::fs::write(other.join(file), "elsewhere\n").unwrap();
    }
    let out = command(
        &dir,
        &[
            "w.wdl",
            &format!("f={}", other.join("f.txt").display()),
            &format!("d={}", other.join("d").display()),
            "--dir",
            "runs",
        ],
    )
    .env("MINIWDL__FILE_IO__OUTPUT_HARDLINKS", "true")
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let rd = run_dir(&dir.join("runs"));
    let linked = |path: &str| std::fs::read_link(rd.join(path)).ok();
    let checked = (
        out.status.code(),
        linked("out/same/f.txt"),
        linked("out/tree/d/sub/b.txt"),
        rd.join("out/tree/d/sub").is_dir() && linked("out/tree/d/sub").is_none(),
        std::fs::read_to_string(rd.join("out/tree/d/a.txt")).ok(),
        stderr.matches("output on another file system").count(),
        stderr.contains("files: 2"),
    );
    std::fs::remove_dir_all(&other).unwrap();
    assert_eq!(
        checked,
        (
            Some(0),
            Some(other.join("f.txt")),
            Some(other.join("d/sub/b.txt")),
            true,
            Some("elsewhere\n".to_string()),
            2,
            true
        ),
        "{stderr}"
    );
}

/// Keeps what it's given in `requests.txt` beside it, a line each, and gives
/// every task two CPUs, with a word for the log; but fails for the task
/// `broken`, and answers nonsense for `confused`.
const HOOK: &str = r#"#!/bin/sh
request="$(cat)"
printf '%s\n' "$request" >> "$(dirname "$0")/requests.txt"
case "$request" in
  *'"task": "broken"'*)
    echo "policy.tsv:7: unknown unit" >&2
    exit 3 ;;
  *'"task": "confused"'*)
    echo '{"runtime": {"cpu": "many"}}' ;;
  *)
    echo '{"runtime": {"cpu": 2, "slurm_partition": "long"},
           "log": [{"level": "notice", "message": "site policy applied", "fields": {"summary": "cpu 1 -> 2"}}]}' ;;
esac
"#;

const HOOKED: &str = r#"version 1.0

workflow w {
  input {
    String who
  }
  call t { input: who = who }
  output {
    String out = t.out
  }
}

task t {
  input {
    String who
  }
  command <<<
    echo "hello ~{who}"
  >>>
  output {
    String out = read_string(stdout())
  }
  runtime {
    cpu: 1
  }
}

task broken {
  command <<<
    echo never
  >>>
}

task confused {
  command <<<
    echo never
  >>>
}
"#;

/// `[task_runtime] hook`: a program that is told of each task and may change
/// its runtime values, once the call cache has been looked in.
#[test]
fn task_hook() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("hook", &[("w.wdl", HOOKED), ("hook.sh", HOOK)]);
    std::fs::set_permissions(dir.join("hook.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let hooked = |args: &[&str]| {
        let mut cmd = command(&dir, args);
        cmd.env(
            "MINIWDL__TASK_RUNTIME__HOOK",
            format!("[\"{}\"]", dir.join("hook.sh").display()),
        )
        .env("MINIWDL__CALL_CACHE__GET", "true")
        .env("MINIWDL__CALL_CACHE__PUT", "true")
        .env("MINIWDL__SITE__POLICY", "strict");
        cmd.output().unwrap()
    };
    let requests = || {
        let text = std::fs::read_to_string(dir.join("requests.txt")).unwrap_or_default();
        text.lines().map(str::to_string).collect::<Vec<_>>()
    };

    let out = hooked(&["w.wdl", "who=you", "--verbose", "--dir", "one"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    // what the hook was told
    let asked = requests();
    assert_eq!(asked.len(), 1, "{asked:?}");
    let request: serde_json::Value = serde_json::from_str(&asked[0]).unwrap();
    assert_eq!(request["hook"], "task");
    assert_eq!(request["version"], 1);
    assert_eq!(request["task"], "t");
    assert_eq!(request["call"], "call-t");
    assert_eq!(request["call_path"], "call-t");
    assert!(request["run_dir"].as_str().unwrap().ends_with("/call-t"));
    assert_eq!(request["runtime"]["cpu"], 1);
    assert!(request["limits"]["cpu"].as_i64().unwrap() >= 1);
    assert_eq!(request["config"]["site"]["policy"], "strict");
    assert_eq!(request["config"]["scheduler"]["container_backend"], "local");
    // what came of its answer: the CPUs the task was given, and its word in
    // the log, with the task's name on it
    assert!(
        stderr.contains("provisioned :: seconds_waited: 0, cpu: 2,"),
        "{stderr}"
    );
    assert!(
        stderr.contains("wdl.w:w.t:call-t NOTICE site policy applied :: summary: \"cpu 1 -> 2\""),
        "{stderr}"
    );
    let log = read(run_dir(&dir.join("one")).join("workflow.log"));
    assert!(log.contains("site policy applied"), "{log}");

    // a task whose outputs come from the cache isn't the hook's business,
    // and one that runs anew is
    assert_eq!(
        hooked(&["w.wdl", "who=you", "--dir", "two"]).status.code(),
        Some(0)
    );
    assert_eq!(requests().len(), 1);
    assert_eq!(
        hooked(&["w.wdl", "who=me", "--dir", "three"]).status.code(),
        Some(0)
    );
    assert_eq!(requests().len(), 2);

    // a hook that fails, or doesn't make sense, fails the task with why
    for (task, why) in [
        ("broken", "exit status 3: policy.tsv:7: unknown unit"),
        (
            "confused",
            "its answer's cpu should be an integer of at least 1",
        ),
    ] {
        let out = hooked(&["w.wdl", "--task", task, "--dir", task, "--error-json"]);
        assert_eq!(out.status.code(), Some(2));
        let error = String::from_utf8_lossy(&out.stdout);
        assert!(error.contains(r#""error": "RuntimeError""#), "{error}");
        assert!(error.contains(&format!("hook.sh: {why}")), "{error}");
    }
}

/// A run directory used again (`-d DIR/.`) starts its event stream over, and a
/// cancel request nobody took for the earlier run doesn't cancel this one.
#[test]
fn a_run_directory_used_again() {
    let wdl = r#"version 1.1
task t {
  input {
    Int nap
  }
  command <<<
    sleep ~{nap}
    echo done
  >>>
  output {
    String out = read_string(stdout())
  }
}
"#;
    let dir = scratch_dir("again", &[("t.wdl", wdl)]);
    // what an earlier run that got no further than starting left behind
    std::fs::create_dir_all(dir.join("here/.ugc/control")).unwrap();
    std::fs::write(
        dir.join("here/.ugc/events.jsonl"),
        concat!(
            r#"{"seq": 1, "time": 1.0, "kind": "run_start", "name": "earlier"}"#,
            "\n",
            r#"{"seq": 2, "time": 2.0, "kind": "run_finished", "error": "InputError"}"#,
            "\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("here/.ugc/control/cancel-late.json"),
        r#"{"action": "cancel"}"#,
    )
    .unwrap();
    // (long enough for the runner to look for requests, as it does each second)
    let out = run(&dir, &["t.wdl", "nap=2", "--dir", "here/."]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let events = read(dir.join("here/.ugc/events.jsonl"));
    assert_eq!(
        events.matches(r#""kind": "run_start""#).count(),
        1,
        "{events}"
    );
    assert!(!events.contains("earlier"), "{events}");
    assert!(!events.contains(r#""kind": "control""#), "{events}");
    assert!(
        dir.join("here/.ugc/control/done/stale-cancel-late.json")
            .exists()
    );
}

/// The runner raises its own limit on open files, and a task's command still
/// starts with the limit the runner was started with.
#[cfg(target_os = "linux")]
#[test]
fn open_files_limit() {
    use std::os::unix::process::CommandExt;
    let wdl = r#"version 1.1
task limits {
  command <<<
    ulimit -Sn
    runner=$(ps -o ppid= -p $PPID | tr -d ' ')
    grep "Max open files" /proc/$runner/limits | awk '{ print $4, $5 }'
  >>>
  output {
    Array[String] seen = read_lines(stdout())
  }
}
"#;
    let dir = scratch_dir("limits", &[("t.wdl", wdl)]);
    let mut cmd = command(&dir, &["t.wdl", "--dir", "runs", "-o", "out.json"]);
    // SAFETY: getrlimit and setrlimit are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            let mut limit: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
            limit.rlim_cur = limit.rlim_max.min(300);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(&read(dir.join("out.json"))).unwrap();
    let seen = v["outputs"]["limits.seen"].as_array().unwrap();
    let (command, runner) = (seen[0].as_str().unwrap(), seen[1].as_str().unwrap());
    let (soft, hard) = runner.split_once(' ').unwrap();
    let wanted = match hard.parse::<u64>() {
        Ok(hard) => hard.min(65536),
        Err(_) => 65536,
    };
    assert_eq!(soft, wanted.to_string(), "{runner}");
    assert_eq!(command, wanted.min(300).to_string());
}

/// With -v, the command's standard error is followed line by line; a line
/// that never ends (megabytes of progress bar) stops the following.
#[test]
fn standard_error_without_end() {
    let wdl = r#"version 1.1
task noisy {
  command <<<
    echo first >&2
    head -c 3000000 /dev/zero | tr '\0' '#' >&2
    sleep 1.5
    echo done
  >>>
  output {
    String out = read_string(stdout())
  }
}
"#;
    let dir = scratch_dir("noisy", &[("t.wdl", wdl)]);
    let out = run(&dir, &["t.wdl", "--dir", "runs", "-v"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        &stderr[..stderr.len().min(2000)]
    );
    assert!(
        stderr.contains("VERBOSE first"),
        "{}",
        &stderr[..stderr.len().min(2000)]
    );
    assert!(
        stderr.contains("log stream is incomplete") && stderr.contains("line > 4KB"),
        "{}",
        &stderr[..stderr.len().min(2000)]
    );
    assert!(stderr.len() < 100_000);
}

/// A signal while the document is still downloading, before there's a run to
/// stop: the process ends, and takes its temporary directory with it.
#[test]
fn signal_before_the_run() {
    use std::io::Read;
    let dir = scratch_dir("early-signal", &[]);
    std::fs::create_dir_all(dir.join("tmp")).unwrap();
    // a server that takes the request and then says nothing
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.read(&mut [0; 1024]);
            std::thread::sleep(Duration::from_secs(20));
        }
    });
    let mut child = command(&dir, &[&format!("http://127.0.0.1:{port}/w.wdl")])
        .env("TMPDIR", dir.join("tmp"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let downloads = || -> Vec<String> {
        std::fs::read_dir(dir.join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    let start = Instant::now();
    while downloads().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        downloads()[0].starts_with("ugc_download_"),
        "{:?}",
        downloads()
    );
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(wait(&mut child), Some(128 + 15));
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(downloads(), Vec::<String>::new());
}

/// Errors from the system are the exceptions Python raises for them, as
/// miniwdl reports them: here, where the run directory can't be made
/// (compared with miniwdl's `provision_run_dir`).
#[test]
fn run_directory_that_cannot_be_made() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("unwritable", &[("w.wdl", SCATTER), ("file", "")]);
    let here = dir.to_str().unwrap();
    let error = |run_dir: &str| {
        let out = run(
            &dir,
            &["w.wdl", "names=a", "--dir", run_dir, "-o", "out.json"],
        );
        assert_eq!(out.status.code(), Some(2));
        let e: serde_json::Value = serde_json::from_str(&read(dir.join("out.json"))).unwrap();
        (
            e["error"].as_str().unwrap().to_string(),
            e["message"].as_str().unwrap().to_string(),
        )
    };
    assert_eq!(
        error("file/sub"),
        (
            "NotADirectoryError".to_string(),
            format!("[Errno 20] Not a directory: '{here}/file/sub'")
        )
    );

    let read_only = dir.join("ro");
    std::fs::create_dir(&read_only).unwrap();
    std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555)).unwrap();
    // (nothing is read-only to root)
    if std::fs::write(read_only.join("probe"), "").is_err() {
        let (class, message) = error("ro");
        assert_eq!(class, "PermissionError");
        let start = format!("[Errno 13] Permission denied: '{here}/ro/");
        assert!(
            message.starts_with(&start) && message.ends_with("_w'"),
            "{message}"
        );
        assert_eq!(
            error("ro/sub"),
            (
                "PermissionError".to_string(),
                format!("[Errno 13] Permission denied: '{here}/ro/sub'")
            )
        );
        assert_eq!(
            error("ro/."),
            (
                "PermissionError".to_string(),
                format!("[Errno 13] Permission denied: '{here}/ro/workflow.log'")
            )
        );
    }
    std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn dry_run() {
    let dir = scratch_dir("dry_run", &[("w.wdl", GATHER), ("a.txt", "a\n")]);
    let out = run(&dir, &["w.wdl", "files=a.txt", "--dry-run"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "workflow w: 2 calls in source, 1 in scatter or if sections
  scatter (f in files)
    call count  task count
  call sum      task sum  after count
"
    );
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("nothing was run")
    );
    let out = run(&dir, &["w.wdl", "files=a.txt", "--dry-run=dot"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("  \"count\" -> \"sum\";\n")
    );
    // nothing ran: no run directory
    let entries: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("_w"))
        .collect();
    assert!(entries.is_empty(), "{entries:?}");
    // the inputs are checked as for a run
    let out = run(&dir, &["w.wdl", "files=missing.txt", "--dry-run"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("File not found: missing.txt")
    );
}

const NESTED: &str = r#"version 1.1

import "inner.wdl"

workflow w {
  scatter (i in range(6)) {
    call inner.inner { input: i = i }
  }
  output {
    Array[Int] out = inner.out
  }
}
"#;

const NESTED_INNER: &str = r#"version 1.1

import "leaf.wdl"

workflow inner {
  input {
    Int i
  }
  scatter (j in range(2)) {
    call leaf.leaf { input: i = i, j = j }
  }
  output {
    Int out = leaf.out[0] + leaf.out[1]
  }
}
"#;

/// Fails where `i` is 1.
const NESTED_LEAF: &str = r#"version 1.1

workflow leaf {
  input {
    Int i
    Int j
    Boolean strict = false
  }
  call work { input: i = i, j = j, strict = strict }
  output {
    Int out = work.out
  }
}

task work {
  input {
    Int i
    Int j
    Boolean strict
  }
  command <<<
    if [ ~{strict} = true ] && [ ~{i} = 1 ]; then
      exit 3
    fi
    echo ~{10 * i + j}
  >>>
  output {
    Int out = read_int(stdout())
  }
}
"#;

/// The states of each subworkflow call in a run's events, and the most that
/// were running at once at each depth.
fn subworkflow_calls(
    events: &str,
) -> (
    std::collections::BTreeMap<String, Vec<String>>,
    std::collections::BTreeMap<usize, usize>,
) {
    let mut states = std::collections::BTreeMap::<String, Vec<String>>::new();
    let mut running = std::collections::BTreeMap::<usize, usize>::new();
    let mut most = std::collections::BTreeMap::<usize, usize>::new();
    for line in events.lines() {
        let e: serde_json::Value = serde_json::from_str(line).unwrap();
        if e["kind"] != "call" {
            continue;
        }
        let call = e["call"].as_str().unwrap().to_string();
        if e["subworkflow"] != true && !states.contains_key(&call) {
            continue;
        }
        let state = e["state"].as_str().unwrap();
        let depth = call.matches('/').count();
        let before = states.entry(call).or_default();
        if state == "RUNNING" {
            *running.entry(depth).or_default() += 1;
        } else if before.last().is_some_and(|s| s == "RUNNING") {
            *running.entry(depth).or_default() -= 1;
        }
        before.push(state.to_string());
        let now = running.get(&depth).copied().unwrap_or(0);
        let m = most.entry(depth).or_default();
        *m = now.max(*m);
    }
    (states, most)
}

#[test]
fn subworkflow_concurrency() {
    let dir = scratch_dir(
        "subworkflows",
        &[
            ("w.wdl", NESTED),
            ("inner.wdl", NESTED_INNER),
            ("leaf.wdl", NESTED_LEAF),
        ],
    );
    // two at once at each depth, whatever the tasks could do
    let out = command(
        &dir,
        &["w.wdl", "--verbose", "--dir", "two", "-o", "out.json"],
    )
    .env("MINIWDL__SCHEDULER__SUBWORKFLOW_CONCURRENCY", "2")
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let outputs: serde_json::Value = serde_json::from_str(&read(dir.join("out.json"))).unwrap();
    assert_eq!(
        outputs["outputs"]["w.out"],
        serde_json::json!([1, 21, 41, 61, 81, 101])
    );
    for depth in 0..2 {
        let line = format!(
            "subworkflow thread pool initialized :: subworkflow_concurrency: 2, call_depth: {depth}"
        );
        assert_eq!(stderr.matches(&line).count(), 1, "{stderr}");
    }
    let events = read(run_dir(&dir.join("two")).join(".ugc/events.jsonl"));
    let (states, most) = subworkflow_calls(&events);
    assert_eq!(states.len(), 18, "{states:?}");
    assert_eq!(most.values().collect::<Vec<_>>(), [&2, &2], "{events}");
    assert!(
        states.values().all(|s| s.last().unwrap() == "DONE"),
        "{states:?}"
    );
    assert_eq!(
        states["call-inner-5"],
        ["QUEUED", "RUNNING", "DONE"],
        "{states:?}"
    );

    // by default, as many as the larger of task_concurrency and the CPUs
    let out = command(&dir, &["w.wdl", "--dir", "all", "-@", "100"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let events = read(run_dir(&dir.join("all")).join(".ugc/events.jsonl"));
    let (states, most) = subworkflow_calls(&events);
    assert_eq!(most.values().collect::<Vec<_>>(), [&6, &12], "{events}");
    assert!(
        states.values().all(|s| s == &["RUNNING", "DONE"]),
        "{states:?}"
    );

    // the calls that never had their turn end with their workflow, without
    // a directory
    let out = command(&dir, &["w.wdl", "inner.leaf.strict=true", "--dir", "one"])
        .env("MINIWDL__SCHEDULER__SUBWORKFLOW_CONCURRENCY", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let rd = run_dir(&dir.join("one"));
    let (states, most) = subworkflow_calls(&read(rd.join(".ugc/events.jsonl")));
    assert_eq!(most.values().collect::<Vec<_>>(), [&1, &1]);
    assert_eq!(states["call-inner-0"], ["RUNNING", "DONE"]);
    assert_eq!(states["call-inner-1"], ["QUEUED", "RUNNING", "FAILED"]);
    for i in 2..6 {
        let call = format!("call-inner-{i}");
        assert_eq!(states[&call], ["QUEUED", "CANCELLED"], "{states:?}");
        assert!(!rd.join(&call).exists());
    }
}

#[test]
fn usage_events_and_report() {
    let dir = scratch_dir("report", &[("w.wdl", SCATTER), ("fail.wdl", FAIL)]);
    let out = run(
        &dir,
        &["w.wdl", "names=a", "names=b", "--dir", "runs", "--report"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rd = run_dir(&dir.join("runs"));
    // what each task used
    let events = read(rd.join(".ugc/events.jsonl"));
    let usage: Vec<serde_json::Value> = events
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["kind"] == "usage")
        .collect();
    assert_eq!(usage.len(), 2, "{events}");
    for u in &usage {
        assert_eq!(u["source"], "rusage");
        assert_eq!(u["attempt"], 1);
        assert!(u["peak_memory_bytes"].as_i64().unwrap() > 0, "{u}");
        assert!(u["cpu_seconds"].as_f64().is_some(), "{u}");
        assert!(u["wall_seconds"].as_f64().is_some(), "{u}");
    }
    // the report and the trace, a row for each task
    let html = read(rd.join("report.html"));
    assert!(html.contains("call-hello-0"), "{html}");
    let trace = read(rd.join("trace.tsv"));
    let rows: Vec<Vec<&str>> = trace.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(rows.len(), 3, "{trace}");
    assert_eq!(rows[0][..4], ["call", "task", "attempt", "state"]);
    let mut calls: Vec<&str> = rows[1..].iter().map(|r| r[0]).collect();
    calls.sort();
    assert_eq!(calls, ["call-hello-0-a", "call-hello-1-b"]);
    assert!(
        rows[1..]
            .iter()
            .all(|r| r[3] == "DONE" && r[14] == "rusage")
    );

    // a failed run's report, and `ugc-wdl report` on it
    let out = run(&dir, &["fail.wdl", "--dir", "failed"]);
    assert_eq!(out.status.code(), Some(3));
    let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .current_dir(dir.join("failed"))
        .args(["report", "-o", "../failed.html", "--trace", "../failed.tsv"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let trace = read(dir.join("failed.tsv"));
    let states: Vec<&str> = trace
        .lines()
        .skip(1)
        .map(|l| l.split('\t').nth(3).unwrap())
        .collect();
    assert_eq!(states, ["RETRIED", "FAILED"], "{trace}");
    assert!(read(dir.join("failed.html")).contains("failed"));
    // without a run
    let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .current_dir(&dir)
        .arg("report")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

const FLAKY: &str = r#"version 1.0
task flaky {
  command <<<
    n=$(cat ../tries 2> /dev/null || echo 0)
    echo $((n + 1)) > ../tries
    if [ "$n" -ge 1 ]; then exit 0; fi
    exit 3
  >>>
  runtime {
    cpu: 1
    maxRetries: 2
  }
}
"#;

/// Writes each request to `requests.txt`; before a retry it asks for 2 CPUs,
/// or with `stop` beside it says that there is to be none.
const RETRY_HOOK: &str = r#"#!/bin/sh
d="$(dirname "$0")"
request="$(cat)"
printf '%s\n' "$request" >> "$d/requests.txt"
case "$request" in
  *'"attempt": 1,'*) exit 0 ;;
esac
if [ -e "$d/stop" ]; then
  echo '{"retry": false, "reason": "twice is enough"}'
else
  echo '{"runtime": {"cpu": 2}, "log": [{"level": "notice", "message": "retry policy applied"}]}'
fi
"#;

/// `[task_runtime] hook_retries`: the hook is asked again before each retry,
/// told how the attempt before ended, and may change the task's resources or
/// end the retries.
#[test]
fn task_hook_before_a_retry() {
    use std::os::unix::fs::PermissionsExt;
    let hooked = |dir: &Path, retries: &str| {
        std::fs::set_permissions(dir.join("hook.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let mut cmd = command(
            dir,
            &["w.wdl", "--verbose", "--dir", "run/.", "--error-json"],
        );
        cmd.env(
            "MINIWDL__TASK_RUNTIME__HOOK",
            format!("[\"{}\"]", dir.join("hook.sh").display()),
        )
        .env("MINIWDL__TASK_RUNTIME__HOOK_RETRIES", retries);
        cmd.output().unwrap()
    };
    let requests = |dir: &Path| -> Vec<serde_json::Value> {
        read(dir.join("requests.txt"))
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };

    // asked before the first attempt and before the retry, which runs with what it answered
    let dir = scratch_dir("hook-retry", &[("w.wdl", FLAKY), ("hook.sh", RETRY_HOOK)]);
    let out = hooked(&dir, "true");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let asked = requests(&dir);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!(asked[0]["attempt"], 1);
    assert!(asked[0]["previous"].is_null());
    assert_eq!(asked[1]["attempt"], 2);
    assert_eq!(asked[1]["previous"]["error"], "CommandFailed");
    assert_eq!(asked[1]["previous"]["exit_status"], 3);
    assert_eq!(asked[1]["previous"]["timed_out"], false);
    assert_eq!(asked[1]["previous"]["out_of_memory"], false);
    assert_eq!(asked[1]["runtime"]["cpu"], 1);
    assert!(stderr.contains("NOTICE retry policy applied"), "{stderr}");
    let provisioned: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("provisioned ::"))
        .collect();
    assert_eq!(provisioned.len(), 2, "{stderr}");
    assert!(
        provisioned[0].contains("cpu: 1,") && provisioned[1].contains("cpu: 2,"),
        "{stderr}"
    );

    // a hook that says no: the task fails with the first attempt's error, and isn't run again
    let dir = scratch_dir(
        "hook-no-retry",
        &[("w.wdl", FLAKY), ("hook.sh", RETRY_HOOK), ("stop", "")],
    );
    let out = hooked(&dir, "true");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert_eq!(read(dir.join("run/tries")).trim(), "1");
    // (and no working directory was made for a second attempt)
    assert!(dir.join("run/work").is_dir());
    assert!(!dir.join("run/work2").exists());
    assert!(
        stderr
            .contains("WARNING task hook: the task is not retried :: reason: \"twice is enough\""),
        "{stderr}"
    );
    let error = String::from_utf8_lossy(&out.stdout);
    assert!(error.contains(r#""error": "CommandFailed""#), "{error}");
    assert!(error.contains(r#""exit_status": 3"#), "{error}");

    // without the setting the hook is asked once, and the retry runs as the first attempt did
    let dir = scratch_dir("hook-once", &[("w.wdl", FLAKY), ("hook.sh", RETRY_HOOK)]);
    let out = hooked(&dir, "false");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(requests(&dir).len(), 1);
}
