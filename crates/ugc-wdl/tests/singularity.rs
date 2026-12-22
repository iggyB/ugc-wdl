//! `ugc-wdl run` with the Singularity backend, using a stand-in for the
//! `singularity` command that runs commands on this host, so these tests need
//! no Singularity. How runs compare with miniwdl's is checked with Apptainer,
//! by the comparisons that are made before a release.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Records its arguments in calls.txt next to it. `--version` prints a
/// version; `pull FILE docker://IMAGE` writes FILE, unless IMAGE is
/// `nosuch:1`, or `slow:1`, of which it writes half and then waits; `exec --pwd DIR [--bind HOST:CONTAINER[:ro]]... IMAGE COMMAND...`
/// prints a line, then runs COMMAND in the host directory bound to DIR.
const FAKE: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/calls.txt"
case "$1" in
  --version)
    echo "fake singularity 1.0"
    ;;
  pull)
    if [ "$3" = docker://nosuch:1 ]; then
      echo "no such image" >&2
      exit 255
    fi
    if [ "$3" = docker://slow:1 ]; then
      echo half > "$2"
      echo $$ > "$(dirname "$0")/pulling.pid"
      exec sleep 60
    fi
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
    echo "fake singularity running"
    cd "$dir" && exec "$@"
    ;;
esac
"#;

const WDL: &str = r#"version 1.1

workflow w {
  input {
    String image = "ubuntu:22.04"
  }
  scatter (who in ["a", "b"]) {
    call hello { input: who = who, image = image }
  }
  output {
    Array[String] greetings = hello.greeting
  }
}

task hello {
  input {
    String who
    String image
  }
  command <<<
    echo "hello ~{who} $GREETING"
  >>>
  output {
    String greeting = read_string(stdout())
  }
  runtime {
    docker: image
  }
}
"#;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("singularity-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::create_dir_all(dir.join("tmp")).unwrap();
    std::fs::write(dir.join("w.wdl"), WDL).unwrap();
    let fake = dir.join("bin/singularity");
    std::fs::write(&fake, FAKE).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn run(dir: &Path, exe: &str, image_cache: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("TMPDIR", dir.join("tmp"))
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "singularity")
        .env("MINIWDL__SINGULARITY__EXE", format!("[\"{exe}\"]"))
        .env("MINIWDL__SINGULARITY__RUN_OPTIONS", "[]")
        .env("MINIWDL__SINGULARITY__IMAGE_CACHE", image_cache)
        .env("MINIWDL__TASK_RUNTIME__ENV", r#"{"GREETING": "it's me"}"#)
        .current_dir(dir)
        .arg("run")
        .arg("w.wdl")
        .args(args)
        .args(["--dir", "runs", "-o", "out.json"])
        .output()
        .unwrap()
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path.as_ref())
        .unwrap_or_else(|e| panic!("{}: {e}", path.as_ref().display()))
}

fn calls(dir: &Path, subcommand: &str) -> Vec<String> {
    read(dir.join("bin/calls.txt"))
        .lines()
        .filter(|l| l.starts_with(subcommand))
        .map(str::to_string)
        .collect()
}

#[test]
fn runs_with_one_pull_per_image() {
    let dir = scratch_dir("run");
    let exe = dir.join("bin/singularity");
    let out = run(&dir, exe.to_str().unwrap(), "", &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outputs = read(dir.join("out.json"));
    assert!(
        outputs.contains(
            "\"w.greetings\": [\n      \"hello a it's me\",\n      \"hello b it's me\"\n    ]"
        ),
        "{outputs}"
    );

    // pulled once, to a temporary directory deleted afterwards
    let pulls = calls(&dir, "pull");
    assert_eq!(pulls.len(), 1, "{pulls:?}");
    let tmp = dir.join("tmp").to_str().unwrap().to_string();
    assert!(
        pulls[0].starts_with(&format!("pull {tmp}/miniwdl_sif_"))
            && pulls[0].ends_with("/docker___ubuntu_22.04.sif docker://ubuntu:22.04"),
        "{pulls:?}"
    );
    assert_eq!(std::fs::read_dir(dir.join("tmp")).unwrap().count(), 0);

    let execs = calls(&dir, "exec");
    assert_eq!(execs.len(), 2, "{execs:?}");
    let call = dir
        .join("runs/_LAST/call-hello-0-a")
        .canonicalize()
        .unwrap();
    let call_s = call.to_str().unwrap();
    // stdout, stderr, the working directory and the command, then /tmp and
    // /var/tmp in a scratch directory
    let exec = execs
        .iter()
        .find(|e| e.contains(call_s))
        .expect("call-hello-0's exec");
    let c = "/mnt/miniwdl_task_container";
    let expected = format!(
        "exec --pwd {c}/work --bind {call_s}/stdout.txt:{c}/stdout.txt \
         --bind {call_s}/stderr.txt:{c}/stderr.txt --bind {call_s}/work:{c}/work \
         --bind {call_s}/command:{c}/command:ro --bind {call_s}/_singularity_tmpdir_"
    );
    assert!(exec.starts_with(&expected), "{exec}\n{expected}");
    let image = pulls[0].split(' ').nth(1).unwrap();
    assert!(
        exec.ends_with(&format!(
            "/var_tmp:/var/tmp {image} /bin/sh -c /bin/bash ../command >> ../stdout.txt 2>> ../stderr.txt"
        )),
        "{exec}"
    );
    // the environment is set in the command, and the scratch directory is gone
    assert!(
        read(call.join("command")).starts_with("export GREETING='it'\"'\"'s me'\n"),
        "{}",
        read(call.join("command"))
    );
    assert!(std::fs::read_dir(&call).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("_singularity_tmpdir_")
    }));
    assert_eq!(
        read(call.join("singularity.log.txt")),
        "fake singularity running\n"
    );
}

/// `alpha` is ready first and has nothing to wait for; `big` has inputs to
/// copy and a working directory to delete.
const FILE_WORK: &str = r#"version 1.2

workflow w {
  input {
    Directory d
    File f
  }
  call alpha
  call big { input: d = d, f = f }
  output {
    Int n = big.n
    File kept = big.kept
  }
}

task big {
  input {
    Directory d
    File f
  }
  command <<<
    cat _miniwdl_inputs/*/f.txt > kept.txt
    find _miniwdl_inputs -type f | wc -l
  >>>
  output {
    Int n = read_int(stdout())
    File kept = "kept.txt"
  }
  runtime {
    docker: "ubuntu:22.04"
  }
}

task alpha {
  command <<<
    echo alpha
  >>>
  runtime {
    docker: "ubuntu:22.04"
  }
}
"#;

/// Copying a task's inputs and deleting its working directory happen as
/// miniwdl has them, and don't keep other tasks waiting meanwhile.
#[test]
fn file_work() {
    let dir = scratch_dir("filework");
    let exe = dir.join("bin/singularity");
    std::fs::write(dir.join("w.wdl"), FILE_WORK).unwrap();
    std::fs::create_dir_all(dir.join("in/d/sub")).unwrap();
    for i in 0..6000 {
        std::fs::write(dir.join(format!("in/d/sub/{i}")), "x").unwrap();
    }
    std::fs::write(dir.join("in/f.txt"), "kept\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .env("TMPDIR", dir.join("tmp"))
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "singularity")
        .env(
            "MINIWDL__SINGULARITY__EXE",
            format!("[\"{}\"]", exe.display()),
        )
        .env("MINIWDL__SINGULARITY__RUN_OPTIONS", "[]")
        .env("MINIWDL__FILE_IO__DELETE_WORK", "success")
        .env("MINIWDL__FILE_IO__OUTPUT_HARDLINKS", "true")
        .current_dir(&dir)
        .args(["run", "w.wdl", "d=in/d", "f=in/f.txt"])
        .args(["--copy-input-files", "--verbose"])
        .args(["--dir", "runs", "-o", "out.json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    // the command had copies of its inputs in its working directory, and
    // nothing of them mounted
    let outputs = read(dir.join("out.json"));
    assert!(outputs.contains("\"w.n\": 6001"), "{outputs}");
    let execs = calls(&dir, "exec");
    let big = execs.iter().find(|c| c.contains("/call-big/")).unwrap();
    assert!(!big.contains("_miniwdl_inputs"), "{big}");
    let call = dir.join("runs/_LAST/call-big");
    let log = read(call.join("task.log"));
    assert_eq!(log.matches("copy host input file").count(), 2, "{log}");

    // its working directory is deleted, the output it's linked to isn't, and
    // what's left is the group's to write
    assert!(log.contains("deleted task work artifacts"), "{log}");
    assert!(!call.join("work").exists());
    assert!(!call.join("command").exists());
    assert_eq!(read(call.join("out/kept/kept.txt")), "kept\n");
    let mode = std::fs::metadata(call.join("stdout.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o660, 0o660, "{mode:o}");

    // the other task ran while the inputs were copied, instead of waiting
    // for that as this one's command does
    let events = read(dir.join("runs/_LAST/.ugc/events.jsonl"));
    let at = |call: &str, state: &str| {
        let line = format!(r#""call": "{call}", "state": "{state}""#);
        events.find(&line).unwrap_or_else(|| panic!("{events}"))
    };
    assert!(
        at("call-alpha", "DONE") < at("call-big", "RUNNING"),
        "{events}"
    );
    assert_eq!(
        events
            .matches(r#""call": "call-big", "state": "PENDING""#)
            .count(),
        1,
        "{events}"
    );
}

/// Inputs that can't be copied fail as miniwdl has them fail, with the
/// exceptions of Python's `shutil` (compared with `shutil.copy` and
/// `shutil.copytree` on the same files).
#[test]
fn inputs_that_cannot_be_copied() {
    let dir = scratch_dir("uncopied");
    let exe = dir.join("bin/singularity");
    std::fs::write(dir.join("w.wdl"), FILE_WORK).unwrap();
    std::fs::create_dir_all(dir.join("in/d/sub")).unwrap();
    std::fs::create_dir_all(dir.join("in/fine")).unwrap();
    for file in ["in/d/a.txt", "in/d/sub/secret", "in/f.txt", "in/secret.txt"] {
        std::fs::write(dir.join(file), "x").unwrap();
    }
    for file in ["in/d/sub/secret", "in/secret.txt"] {
        std::fs::set_permissions(dir.join(file), std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    if std::fs::read(dir.join("in/secret.txt")).is_ok() {
        // (nothing is unreadable to root)
        return;
    }
    let here = dir.to_str().unwrap();
    let error = |d: &str, f: &str| {
        let _ = std::fs::remove_dir_all(dir.join("runs"));
        let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &dir)
            .env("TMPDIR", dir.join("tmp"))
            .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "singularity")
            .env(
                "MINIWDL__SINGULARITY__EXE",
                format!("[\"{}\"]", exe.display()),
            )
            .env("MINIWDL__SINGULARITY__RUN_OPTIONS", "[]")
            .current_dir(&dir)
            .args(["run", "w.wdl", &format!("d={d}"), &format!("f={f}")])
            .args(["--copy-input-files", "--dir", "runs", "-o", "out.json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let text = read(dir.join("out.json"));
        let cause = text.split_once("\"cause\": {").unwrap().1;
        let field = |name: &str| {
            let start = format!("\"{name}\": \"");
            let rest = cause.split_once(&start).unwrap().1;
            rest.split_once("\",\n").unwrap().0.replace("\\\"", "\"")
        };
        (field("error"), field("message"))
    };

    // a file
    assert_eq!(
        error("in/fine", "in/secret.txt"),
        (
            "PermissionError".to_string(),
            format!("[Errno 13] Permission denied: '{here}/in/secret.txt'")
        )
    );

    // a file in a directory, which is left for the end
    let (class, message) = error("in/d", "in/f.txt");
    assert_eq!(class, "Error");
    let copy = std::fs::canonicalize(dir.join("runs/_LAST"))
        .unwrap()
        .join("call-big/work/_miniwdl_inputs/0/d/sub/secret");
    assert_eq!(
        message,
        format!(
            "[('{here}/in/d/sub/secret', '{}', \"[Errno 13] Permission denied: \
             '{here}/in/d/sub/secret'\")]",
            copy.display()
        )
    );
    assert!(
        copy.parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("a.txt")
            .is_file()
    );
}

const TIMES: &str = r#"version 1.2

task t {
  input {
    Directory d
    File f
  }
  command <<<
    cd _miniwdl_inputs/*/d && stat -c '%Y %n' . sub old.txt sub/older.txt
  >>>
  output {
    Array[String] times = read_lines(stdout())
  }
  runtime {
    docker: "ubuntu:22.04"
  }
}
"#;

/// The files and directories of a Directory input that's copied keep their
/// times, as with miniwdl (Python's `shutil.copytree`): a command may go by
/// which of two files is the newer.
#[test]
fn copied_directories_keep_their_times() {
    let dir = scratch_dir("times");
    let exe = dir.join("bin/singularity");
    std::fs::write(dir.join("w.wdl"), TIMES).unwrap();
    std::fs::create_dir_all(dir.join("in/d/sub")).unwrap();
    std::fs::write(dir.join("in/f.txt"), "f").unwrap();
    let at = |seconds: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
    // (deepest first: making a file changes its directory's time)
    for (path, seconds) in [
        ("in/d/sub/older.txt", 1_000_000_000),
        ("in/d/old.txt", 1_200_000_000),
        ("in/d/sub", 1_300_000_000),
        ("in/d", 1_400_000_000),
    ] {
        let path = dir.join(path);
        if !path.is_dir() {
            std::fs::write(&path, "x").unwrap();
        }
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(at(seconds))
            .unwrap();
    }
    let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .env("TMPDIR", dir.join("tmp"))
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "singularity")
        .env(
            "MINIWDL__SINGULARITY__EXE",
            format!("[\"{}\"]", exe.display()),
        )
        .env("MINIWDL__SINGULARITY__RUN_OPTIONS", "[]")
        .current_dir(&dir)
        .args(["run", "w.wdl", "d=in/d", "f=in/f.txt"])
        .args(["--copy-input-files", "--dir", "runs", "-o", "out.json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outputs = read(dir.join("out.json"));
    for line in [
        "1400000000 .",
        "1300000000 sub",
        "1200000000 old.txt",
        "1000000000 sub/older.txt",
    ] {
        assert!(outputs.contains(&format!("\"{line}\"")), "{outputs}");
    }
}

#[test]
fn image_cache() {
    let dir = scratch_dir("cache");
    let exe = dir.join("bin/singularity");
    let cache = dir.join("images");
    let cache_s = cache.to_str().unwrap();
    for _ in 0..2 {
        let out = run(&dir, exe.to_str().unwrap(), cache_s, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
    }
    // pulled by the first run only
    assert_eq!(
        calls(&dir, "pull"),
        [format!(
            "pull {cache_s}/docker___ubuntu_22.04.sif docker://ubuntu:22.04"
        )]
    );
    assert_eq!(calls(&dir, "exec").len(), 4);
}

#[test]
fn errors() {
    let dir = scratch_dir("errors");
    let exe = dir.join("bin/singularity");
    let cache = dir.join("images");
    let cache_s = cache.to_str().unwrap();

    let out = run(&dir, exe.to_str().unwrap(), cache_s, &["image=nosuch:1"]);
    assert_eq!(out.status.code(), Some(2));
    let error = read(dir.join("out.json"));
    assert!(error.contains(r#""error": "DownloadFailed""#), "{error}");
    assert!(
        error.contains(&format!(
            r#""message": "unable to download {cache_s}/docker___nosuch_1.sif""#
        )),
        "{error}"
    );

    let out = run(&dir, "/no/such/singularity", cache_s, &[]);
    assert_eq!(out.status.code(), Some(2));
    let error = read(dir.join("out.json"));
    assert!(error.contains(r#""error": "RuntimeError""#), "{error}");
    assert!(
        error.contains(
            "Unable to check `/no/such/singularity --version`; verify Singularity installation"
        ),
        "{error}"
    );
}

/// A run told to stop while an image is still being pulled stops the pull,
/// which isn't in its process group, and doesn't leave the half-pulled image
/// in the cache for the next run to use.
#[test]
fn stopped_while_pulling() {
    let dir = scratch_dir("stopped");
    let exe = dir.join("bin/singularity");
    let cache = dir.join("cache");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .env("TMPDIR", dir.join("tmp"))
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "singularity")
        .env(
            "MINIWDL__SINGULARITY__EXE",
            format!("[\"{}\"]", exe.display()),
        )
        .env("MINIWDL__SINGULARITY__RUN_OPTIONS", "[]")
        .env("MINIWDL__SINGULARITY__IMAGE_CACHE", &cache)
        .current_dir(&dir)
        .args(["run", "w.wdl", "image=slow:1", "--dir", "runs"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let sif = cache.join("docker___slow_1.sif");
    let pid_file = dir.join("bin/pulling.pid");
    let start = std::time::Instant::now();
    let wait_until = |what: &dyn Fn() -> bool| {
        while !what() {
            assert!(start.elapsed() < std::time::Duration::from_secs(20));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    wait_until(&|| sif.exists() && pid_file.exists());
    let pulling = read(&pid_file).trim().to_string();
    let alive = || Path::new("/proc").join(&pulling).exists();
    assert!(alive());
    // (to the runner alone, as `kill` or a job scheduler would)
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(2));
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
    assert!(!alive());
    assert!(!sif.exists());
}
