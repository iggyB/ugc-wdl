//! `ugc-wdl run` with input files given as URIs, using stand-ins for the
//! downloader tools (aria2c, the AWS CLI and gsutil) that copy files from a
//! directory instead of the network, and the local backend, so these tests need
//! neither Docker nor the network. How downloads compare with miniwdl's is
//! checked with Docker, by the comparisons that are made before a release.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `aria2c [options] URI`: copies srv/web/HOST/PATH into the current directory.
const ARIA2C: &str = r#"#!/bin/sh
d="$(dirname "$0")"
for uri in "$@"; do :; done
echo "aria2c $uri" >> "$d/calls.txt"
rest="${uri#*://}"
src="$d/../srv/web/${rest%%\?*}"
if [ ! -f "$src" ]; then
  echo "errorCode=3 Resource not found: $uri" >&2
  exit 3
fi
cp "$src" .
"#;

/// `aws s3 cp [--no-sign-request] URI DEST`: copies srv/s3/BUCKET/KEY.
const AWS: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "aws $*" >> "$d/calls.txt"
for a in "$@"; do
  case "$a" in s3://*) uri="$a" ;; esac
done
for dest in "$@"; do :; done
src="$d/../srv/s3/${uri#s3://}"
[ -f "$src" ] && cp "$src" "$dest"
"#;

/// `gsutil -q cp URI DEST`: copies srv/gs/BUCKET/PATH.
const GSUTIL: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "gsutil $*" >> "$d/calls.txt"
for a in "$@"; do
  case "$a" in gs://*) uri="$a" ;; esac
done
for dest in "$@"; do :; done
src="$d/../srv/gs/${uri#gs://}"
[ -f "$src" ] && cp "$src" "$dest"
"#;

const WORKFLOW: &str = r#"version 1.0

workflow w {
  input {
    File f
    File g = "gs://bucket/data/g.txt"
  }
  call count { input: f = f }
  call count as count_s3 { input: f = "s3://bucket/data/" + "s3.txt" }
  output {
    Int lines = count.lines
    Int s3_lines = count_s3.lines
    String first = read_lines(f)[0]
    File same = f
    String g_text = read_string(g)
  }
}

task count {
  input {
    File f
  }
  command <<<
    wc -l < "~{f}"
  >>>
  output {
    Int lines = read_int(stdout())
  }
}
"#;

const TASK: &str = r#"version 1.0

task t {
  input {
    Array[File] files
    File extra = "https://example.com/data/extra.txt"
  }
  command <<<
    cat ~{sep=" " files} "~{extra}"
  >>>
  output {
    Array[String] lines = read_lines(stdout())
  }
}
"#;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("download-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, text) in [
        ("w.wdl", WORKFLOW),
        ("t.wdl", TASK),
        ("bin/aria2c", ARIA2C),
        ("bin/aws", AWS),
        ("bin/gsutil", GSUTIL),
        ("srv/web/example.com/data/lines.txt", "one\ntwo\nthree\n"),
        ("srv/web/example.com/data/extra.txt", "extra\n"),
        ("srv/s3/bucket/data/s3.txt", "s3\n"),
        ("srv/gs/bucket/data/g.txt", "from gs\n"),
    ] {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        if path.parent().unwrap().ends_with("bin") {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    dir
}

fn run(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let path = format!("{}:/usr/bin:/bin", dir.join("bin").display());
    Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir)
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "local")
        .envs(env.iter().copied())
        .current_dir(dir)
        .arg("run")
        .args(args)
        .output()
        .unwrap()
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path.as_ref())
        .unwrap_or_else(|e| panic!("{}: {e}", path.as_ref().display()))
}

fn json(path: impl AsRef<Path>) -> serde_json::Value {
    serde_json::from_str(&read(path)).unwrap()
}

fn calls(dir: &Path) -> Vec<String> {
    read(dir.join("bin/calls.txt"))
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn workflow_downloads() {
    let dir = scratch_dir("workflow");
    let out = run(
        &dir,
        &[],
        &[
            "w.wdl",
            "f=https://example.com/data/lines.txt",
            "--dir",
            "runs",
            "-o",
            "out.json",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let outputs = &json(dir.join("out.json"))["outputs"];
    assert_eq!(outputs["w.lines"], 3);
    assert_eq!(outputs["w.s3_lines"], 1);
    assert_eq!(outputs["w.first"], "one");
    assert_eq!(outputs["w.g_text"], "from gs");
    let same = outputs["w.same"].as_str().unwrap();
    assert!(same.ends_with("/out/same/lines.txt"), "{same}");
    assert_eq!(read(same), "one\ntwo\nthree\n");

    // each URI once: the workflow's two inputs before it starts (in download/0
    // and download/1), and the URI made for count_s3 by that call
    let mut made = calls(&dir);
    made.sort();
    assert_eq!(
        made,
        [
            "aria2c https://example.com/data/lines.txt",
            "aws s3 cp s3://bucket/data/s3.txt __out/",
            "gsutil -q cp gs://bucket/data/g.txt __out/",
        ]
    );
    let run_dir = dir.join("runs/_LAST").canonicalize().unwrap();
    for n in ["0", "1"] {
        let d = run_dir.join("download").join(n);
        assert!(d.join("task.log").is_file(), "{}", d.display());
        assert!(d.join("outputs.json").is_file(), "{}", d.display());
    }
    let s3 = run_dir.join("call-count_s3/download/0");
    assert_eq!(
        json(s3.join("inputs.json")),
        serde_json::json!({
            "uri": "s3://bucket/data/s3.txt",
            "docker": "ghcr.io/miniwdl-ext/miniwdl-tools:Id_sha256_c3299d7630b98473346aa7aa48f2fe57844828e4aa4ffee72c7f66d89101ab03",
            "aws_credentials": null
        })
    );
    // the calls' inputs.json have the URIs; the commands saw the local copies
    assert_eq!(
        json(run_dir.join("call-count/inputs.json"))["f"],
        "https://example.com/data/lines.txt"
    );
    let log = read(run_dir.join("workflow.log"));
    assert!(log.contains("downloading input URIs :: count: 2"), "{log}");
    assert!(
        log.contains("processed input URIs :: cached: 0, downloaded: 2, downloaded_bytes: 22"),
        "{log}"
    );
    let log = read(run_dir.join("call-count/task.log"));
    assert!(
        log.contains("processed input URIs :: downloaded: 0, downloaded_bytes: 0, cached: 1"),
        "{log}"
    );
    let log = read(run_dir.join("call-count_s3/task.log"));
    assert!(
        log.contains("processed input URIs :: downloaded: 1, downloaded_bytes: 3, cached: 0"),
        "{log}"
    );
}

#[test]
fn task_downloads_in_order() {
    let dir = scratch_dir("task");
    let inputs = r#"{"files": ["https://example.com/data/lines.txt", "s3://bucket/data/s3.txt", "https://example.com/data/lines.txt"]}"#;
    let out = run(
        &dir,
        &[],
        &["t.wdl", "-i", inputs, "--dir", "runs", "-o", "out.json"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let outputs = &json(dir.join("out.json"))["outputs"];
    assert_eq!(
        outputs["t.lines"],
        serde_json::json!(["one", "two", "three", "s3", "one", "two", "three", "extra"])
    );
    // the default first, then the inputs in order; the repeat is found in the
    // run's downloads
    assert_eq!(
        calls(&dir),
        [
            "aria2c https://example.com/data/extra.txt",
            "aria2c https://example.com/data/lines.txt",
            "aws s3 cp s3://bucket/data/s3.txt __out/",
        ]
    );
    let run_dir = dir.join("runs/_LAST").canonicalize().unwrap();
    for (n, uri) in [
        ("0", "https://example.com/data/extra.txt"),
        ("1", "https://example.com/data/lines.txt"),
        ("2", "s3://bucket/data/s3.txt"),
    ] {
        let inputs = json(run_dir.join("download").join(n).join("inputs.json"));
        assert_eq!(inputs["uri"], uri);
    }
    // (no _LAST link among the numbered download directories)
    assert!(!run_dir.join("download/_LAST").exists());
    let log = read(run_dir.join("task.log"));
    assert!(
        log.contains("processed input URIs :: downloaded: 3, downloaded_bytes: 23, cached: 1"),
        "{log}"
    );
}

#[test]
fn download_cache() {
    let dir = scratch_dir("cache");
    let cache = dir.join("cache");
    let cache = cache.to_str().unwrap();
    let put = [
        ("MINIWDL__DOWNLOAD_CACHE__PUT", "true"),
        ("MINIWDL__DOWNLOAD_CACHE__DIR", cache),
    ];
    let args = [
        "w.wdl",
        "f=https://example.com/data/lines.txt?x=1",
        "--dir",
        "runs",
    ];
    let out = run(&dir, &put, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // URIs with a query aren't cached
    let entries = [
        "files/gs/bucket/_data/g.txt",
        "files/s3/bucket/_data/s3.txt",
    ];
    for e in entries {
        assert!(Path::new(cache).join(e).is_file(), "{e}");
    }
    assert!(!Path::new(cache).join("files/https").exists());
    assert!(Path::new(cache).join("_miniwdl_flock").is_file());
    // the downloads into the cache ran in its ops/ directory
    assert!(Path::new(cache).join("ops/_LAST/task.log").is_file());
    // only the URI with a query downloaded into the run directory
    let run_dir = dir.join("runs/_LAST").canonicalize().unwrap();
    assert_eq!(
        std::fs::read_dir(run_dir.join("download")).unwrap().count(),
        1
    );
    assert!(!run_dir.join("call-count_s3/download").exists());
    assert_eq!(calls(&dir).len(), 3);

    // a second run finds them in the cache
    let get = [
        ("MINIWDL__DOWNLOAD_CACHE__GET", "true"),
        ("MINIWDL__DOWNLOAD_CACHE__DIR", cache),
    ];
    let mut verbose = args.to_vec();
    verbose.push("--verbose");
    let out = run(&dir, &get, &verbose);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(calls(&dir).len(), 4, "only the URI with a query again");
    let run_dir = dir.join("runs/_LAST").canonicalize().unwrap();
    let log = read(run_dir.join("workflow.log"));
    assert!(log.contains("found in download cache"), "{log}");
    assert!(
        log.contains("processed input URIs :: cached: 1, downloaded: 1"),
        "{log}"
    );

    // --no-cache downloads again, leaving the cache as it is
    let mut no_cache = args.to_vec();
    no_cache.push("--no-cache");
    let both = [put[0], get[0], put[1]];
    let out = run(&dir, &both, &no_cache);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(calls(&dir).len(), 7);
    let run_dir = dir.join("runs/_LAST").canonicalize().unwrap();
    let log = read(run_dir.join("workflow.log"));
    assert!(
        log.contains("ignored a previously-cached download, which remains in the cache"),
        "{log}"
    );
}

#[test]
fn failed_download() {
    let dir = scratch_dir("failed");
    let out = run(
        &dir,
        &[],
        &[
            "w.wdl",
            "f=https://example.com/data/missing.txt",
            "--dir",
            "runs",
            "-o",
            "out.json",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    let error = json(dir.join("out.json"));
    assert_eq!(error["error"], "RunFailed");
    assert_eq!(error["cause"]["error"], "DownloadFailed");
    assert_eq!(
        error["cause"]["message"],
        "unable to download https://example.com/data/missing.txt"
    );
    // the downloader task's own error (the other download, of g, may have been
    // cancelled when this one failed, if it hadn't finished yet)
    let run_dir = dir.join("runs/_LAST").canonicalize().unwrap();
    let failed: Vec<_> = std::fs::read_dir(run_dir.join("download"))
        .unwrap()
        .map(|e| e.unwrap().path().join("error.json"))
        .filter(|p| p.exists())
        .map(json)
        .filter(|e| e["cause"]["error"] != "Terminated")
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    let download = &failed[0];
    assert_eq!(download["run"], "download-aria2c");
    assert_eq!(download["cause"]["error"], "CommandFailed");
}

#[test]
fn download_cache_dir_within_root() {
    let dir = scratch_dir("root");
    let root = dir.to_str().unwrap();
    let out = run(
        &dir,
        &[
            ("MINIWDL__FILE_IO__ROOT", root),
            ("MINIWDL__DOWNLOAD_CACHE__PUT", "true"),
            ("MINIWDL__DOWNLOAD_CACHE__DIR", "/tmp/elsewhere"),
        ],
        &["w.wdl", "f=https://example.com/data/lines.txt"],
    );
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "configuration error: 'download_cache.dir' must be within the `file_io.root' directory"
        ),
        "{stderr}"
    );
}

#[test]
fn cache_downloads_started_together() {
    // three downloads of one kind into the cache at once: each needs its own
    // timestamped run directory in ops/, so they start a second apart
    let dir = scratch_dir("together");
    for name in ["a", "b", "c"] {
        let path = dir.join(format!("srv/web/example.com/{name}.txt"));
        std::fs::write(path, name).unwrap();
    }
    let cache = dir.join("cache");
    let out = run(
        &dir,
        &[
            ("MINIWDL__DOWNLOAD_CACHE__PUT", "true"),
            ("MINIWDL__DOWNLOAD_CACHE__DIR", cache.to_str().unwrap()),
        ],
        &[
            "t.wdl",
            "files=https://example.com/a.txt",
            "files=https://example.com/b.txt",
            "files=https://example.com/c.txt",
            "extra=https://example.com/a.txt",
            "--dir",
            "runs",
            "-o",
            "out.json",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let outputs = &json(dir.join("out.json"))["outputs"];
    assert_eq!(outputs["t.lines"], serde_json::json!(["abca"]));
    let ops: Vec<String> = std::fs::read_dir(cache.join("ops"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "_LAST")
        .collect();
    assert_eq!(ops.len(), 3, "{ops:?}");
    assert!(ops.iter().all(|n| n.ends_with("_aria2c")), "{ops:?}");
    for name in ["a", "b", "c"] {
        let p = cache.join(format!("files/https/example.com/_/{name}.txt"));
        assert_eq!(read(&p), name);
    }
}

/// A download is a run of its own, with its log locked to show that it's
/// going: but only while it is, not for as long as the run that asked for it
/// (which would keep a file open for every download of a run).
#[test]
fn downloads_let_go_of_their_logs() {
    let dir = scratch_dir("locks");
    let wdl = r#"version 1.0

workflow w {
  input {
    File f
    File g = "gs://bucket/data/g.txt"
  }
  call look { input: f = f, g = g }
  output {
    Array[String] logs = look.logs
    Array[String] locked = look.locked
  }
}

task look {
  input {
    File f
    File g
  }
  command <<<
    cat ~{f} ~{g} > /dev/null
    for log in $(find ../.. -name task.log | sort); do
      echo "$log" >> logs.txt
      flock --shared --nonblock "$log" true || echo "$log" >> locked.txt
    done
    touch locked.txt
  >>>
  output {
    Array[String] logs = read_lines("logs.txt")
    Array[String] locked = read_lines("locked.txt")
  }
}
"#;
    std::fs::write(dir.join("look.wdl"), wdl).unwrap();
    let out = run(
        &dir,
        &[],
        &[
            "look.wdl",
            "f=https://example.com/data/lines.txt",
            "--dir",
            "runs",
            "-o",
            "out.json",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let outputs = json(dir.join("out.json"));
    let logs = outputs["outputs"]["w.logs"].as_array().unwrap();
    // the two downloads' and the task's own
    assert_eq!(logs.len(), 3, "{logs:?}");
    assert_eq!(outputs["outputs"]["w.locked"].as_array().unwrap().len(), 0);
}

/// Runs a container's command on this host (as the stand-in in
/// tests/singularity.rs does). With a file named `interrupt` beside it, it
/// then interrupts the runner, and exits 0 when the runner stops it: a
/// download that ends well after the run has begun to stop.
const SINGULARITY: &str = r#"#!/bin/sh
d="$(dirname "$0")"
case "$1" in
  --version)
    echo "fake singularity 1.0"
    ;;
  pull)
    echo sif > "$2"
    ;;
  exec)
    pwd="$3"
    shift 3
    while [ "$1" = --bind ]; do
      bind="$2"
      case "$bind" in *:ro) bind="${bind%:ro}" ;; esac
      if [ "${bind#*:}" = "$pwd" ]; then
        dir="${bind%%:*}"
      fi
      shift 2
    done
    shift
    cd "$dir" || exit 1
    "$@" &
    wait $!
    rc=$?
    if [ "$rc" = 0 ] && rm "$d/interrupt" 2> /dev/null; then
      trap 'exit 0' TERM
      while [ ! -s "$d/runner.pid" ]; do sleep 0.05; done
      kill -INT "$(cat "$d/runner.pid")"
      sleep 30 &
      wait $!
    fi
    exit "$rc"
    ;;
esac
"#;

/// With downloads one at a time, the run is interrupted while the first is
/// going, and that download ends well all the same. The next one mustn't be
/// started, nor waited for.
#[test]
fn interrupted_between_downloads() {
    let dir = scratch_dir("interrupted");
    let exe = dir.join("bin/singularity");
    std::fs::write(&exe, SINGULARITY).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("bin/interrupt"), "").unwrap();
    std::fs::create_dir_all(dir.join("tmp")).unwrap();
    let path = format!("{}:/usr/bin:/bin", dir.join("bin").display());
    let mut child = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", path)
        .env("HOME", &dir)
        .env("TMPDIR", dir.join("tmp"))
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "singularity")
        .env("MINIWDL__SCHEDULER__DOWNLOAD_CONCURRENCY", "1")
        .env(
            "MINIWDL__SINGULARITY__EXE",
            format!("[\"{}\"]", exe.display()),
        )
        .env("MINIWDL__SINGULARITY__RUN_OPTIONS", "[]")
        .env("MINIWDL__SINGULARITY__IMAGE_CACHE", dir.join("sif"))
        .current_dir(&dir)
        .args(["run", "w.wdl", "f=https://example.com/data/lines.txt"])
        .args(["--dir", "runs"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::fs::write(dir.join("bin/runner.pid"), child.id().to_string()).unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > std::time::Duration::from_secs(30) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the run didn't end");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(2));
    // (the stand-in did interrupt it, during the first of the two downloads)
    assert!(!dir.join("bin/interrupt").exists());
    assert_eq!(calls(&dir).len(), 1, "{:?}", calls(&dir));
    let log = read(dir.join("runs/_LAST/workflow.log"));
    assert!(log.contains("aborting workflow :: signal: 2"), "{log}");
}
