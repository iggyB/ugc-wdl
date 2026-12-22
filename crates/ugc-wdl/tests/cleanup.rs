//! `ugc-wdl cleanup`, on runs made with the local backend and the call
//! cache.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const WDL: &str = r#"version 1.1
workflow w {
  input {
    String tag
  }
  call big
  call small { input: tag = tag, f = big.out }
  output {
    File o = small.out
  }
}
task big {
  command <<<
    head -c 100000 /dev/zero > big.bin
  >>>
  output {
    File out = "big.bin"
  }
}
task small {
  input {
    String tag
    File f
  }
  command <<<
    echo ~{tag} > s.txt
  >>>
  output {
    File out = "s.txt"
  }
}
"#;

const FAIL: &str = r#"version 1.1
task t {
  command <<<
    exit 1
  >>>
}
"#;

const SLEEP: &str = r#"version 1.1
task s {
  command <<<
    touch started
    sleep 30
  >>>
}
"#;

const USE: &str = r#"version 1.1
task use {
  input {
    File f
  }
  command <<<
    cat ~{f} > copy.txt
  >>>
  output {
    File out = "copy.txt"
  }
}
"#;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("cleanup-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in [
        ("w.wdl", WDL),
        ("fail.wdl", FAIL),
        ("sleep.wdl", SLEEP),
        ("use.wdl", USE),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
    dir
}

fn ugc(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"));
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "local")
        .env("MINIWDL__CALL_CACHE__GET", "true")
        .env("MINIWDL__CALL_CACHE__PUT", "true")
        .env("MINIWDL__CALL_CACHE__DIR", dir.join("cache"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null());
    cmd
}

fn run(dir: &Path, args: &[&str]) -> Output {
    let out = ugc(dir, args).output().unwrap();
    // (run directories are named to the second)
    std::thread::sleep(Duration::from_millis(1100));
    out
}

fn runs(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("runs"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "_LAST")
        .collect();
    names.sort();
    names
}

#[test]
fn keeps_newest_runs_and_what_they_use() {
    let dir = scratch_dir("keep");
    for tag in ["a", "b", "c"] {
        let out = run(
            &dir,
            &["run", "w.wdl", &format!("tag={tag}"), "--dir", "runs"],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = run(&dir, &["run", "fail.wdl", "--dir", "runs"]);
    assert!(!out.status.success());
    let names = runs(&dir);
    assert_eq!(names.len(), 4, "{names:?}");
    let (a, b, c, failed) = (&names[0], &names[1], &names[2], &names[3]);

    // the newest run's `big` came from the first run, through the call cache
    let dry = ugc(&dir, &["cleanup", "runs", "--dry-run"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&dry.stdout);
    assert!(dry.status.success(), "{text}");
    let line = |name: &str| {
        text.lines()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("{name}: {text}"))
            .split_whitespace()
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(line(a), "prune", "{text}");
    assert_eq!(line(b), "delete", "{text}");
    assert_eq!(line(c), "keep", "{text}");
    assert_eq!(line(failed), "keep", "{text}");
    assert!(text.contains("would free"), "{text}");
    assert_eq!(runs(&dir).len(), 4);

    // without a terminal to ask on, it wants --yes
    let out = ugc(&dir, &["cleanup", "runs"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(runs(&dir).len(), 4);

    let out = ugc(&dir, &["cleanup", "runs", "--yes"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(runs(&dir), [a.clone(), c.clone(), failed.clone()]);
    let pruned = dir.join("runs").join(a);
    assert!(
        pruned.join("call-big/big.bin").exists() || pruned.join("call-big/work/big.bin").exists()
    );
    assert!(!pruned.join("call-small").exists());
    assert!(pruned.join("workflow.log").exists());
    // the kept run's outputs are all there
    let outputs = std::fs::read_to_string(dir.join("runs").join(c).join("outputs.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&outputs).unwrap();
    assert!(Path::new(v["w.o"].as_str().unwrap()).exists(), "{outputs}");

    // what's left of the first run isn't one of the two newest successes
    let dry = ugc(&dir, &["cleanup", "runs", "-n", "--keep", "2"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&dry.stdout);
    assert!(text.contains("nothing to delete"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("prune") && l.contains(a.as_str())),
        "{text}"
    );

    // --keep-cached says so when there's no cache where it looks
    let dry = ugc(&dir, &["cleanup", "runs", "-n", "--keep-cached"])
        .env("MINIWDL__CALL_CACHE__DIR", dir.join("no-such-cache"))
        .output()
        .unwrap();
    let warning = String::from_utf8_lossy(&dry.stderr);
    assert!(dry.status.success(), "{warning}");
    assert!(
        warning.contains("--keep-cached keeps nothing more, as there's no call cache at"),
        "{warning}"
    );
    let dry = ugc(&dir, &["cleanup", "runs", "-n", "--keep-cached"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&dry.stderr), "");
}

/// A run given another's output is given the path of the link under that
/// run's `out/`, which has to stay along with the file it points at.
#[test]
fn keeps_the_output_links_that_kept_runs_were_given() {
    let dir = scratch_dir("links");
    let out = run(&dir, &["run", "w.wdl", "tag=a", "--dir", "runs"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = runs(&dir)[0].clone();
    let given = dir.join("runs").join(&first).join("out/o/s.txt");
    assert!(given.is_symlink(), "{given:?}");
    let out = run(
        &dir,
        &[
            "run",
            "use.wdl",
            &format!("f={}", given.display()),
            "--dir",
            "runs",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = ugc(&dir, &["cleanup", "runs", "--yes"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(
        text.lines().any(|l| l.starts_with("prune")
            && l.contains(&first)
            && l.contains("(keeps 1 call and 1 other path that kept runs use)")),
        "{text}"
    );
    let pruned = dir.join("runs").join(&first);
    assert_eq!(std::fs::read_to_string(&given).unwrap(), "a\n");
    assert!(pruned.join("call-small").exists());
    assert!(!pruned.join("call-big").exists());
    assert!(!pruned.join("wdl").exists());
}

#[test]
fn leaves_runs_that_are_going() {
    let dir = scratch_dir("going");
    let out = run(&dir, &["run", "fail.wdl", "--dir", "runs"]);
    assert!(!out.status.success());
    let out = run(&dir, &["run", "fail.wdl", "--dir", "runs"]);
    assert!(!out.status.success());
    let mut child = ugc(&dir, &["run", "sleep.wdl", "--dir", "runs"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let started = loop {
        let found = runs(&dir)
            .into_iter()
            .find(|n| dir.join("runs").join(n).join("work/started").exists());
        if let Some(n) = found {
            break n;
        }
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(50));
    };
    // (the newest, and _LAST, is the one going, so the two failed runs go)
    let out = ugc(&dir, &["cleanup", "runs", "-y"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let _ = child.kill();
    let _ = child.wait();
    assert!(out.status.success(), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("keep") && l.contains(&started) && l.ends_with("still going")),
        "{text}"
    );
    assert_eq!(runs(&dir), [started]);
}
