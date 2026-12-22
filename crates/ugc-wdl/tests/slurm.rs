//! `ugc-wdl run` with the Slurm backends, using stand-ins for `sbatch`,
//! `squeue`, `sacct`, `scancel` and `singularity` that run jobs on this host,
//! so these tests need no Slurm. How runs compare with miniwdl-slurm's is
//! checked on a real (one-node) cluster, by the comparisons that are made
//! before a release.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Records its arguments, numbers the job, and runs the script it reads in the
/// background (or before exiting, with --wait), with the job's output in
/// slurm-JOB.out. A job that exits 42, 45 or 46 is then forgotten, as if it
/// ended long ago, so that only sacct knows of it (if it does). With
/// FAKE_SBATCH=refuse it submits nothing, and with FAKE_SBATCH=note it prints
/// a note as a site's submit plugin might.
const SBATCH: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "sbatch $*" >> "$d/calls.txt"
if [ "$FAKE_SBATCH" = refuse ]; then
  cat > /dev/null
  echo "sbatch: error: Batch job submission failed: Invalid partition name specified" >&2
  exit 1
fi
# (a lock the shell makes itself: two `mkdir`s of one directory can both
# succeed with the coreutils of Ubuntu 26.04)
while ! (set -C; : > "$d/lock") 2> /dev/null; do sleep 0.01; done
n=$(($(cat "$d/next" 2> /dev/null || echo 100) + 1))
echo "$n" > "$d/next"
rm -f "$d/lock"
mkdir -p "$d/jobs"
cat > "$d/jobs/$n.sh"
if [ "$FAKE_SBATCH" = note ]; then
  echo "sbatch: NOTE: your account has used 91% of its allocation" >&2
fi
for a in "$@"; do
  if [ "$a" = --wait ]; then
    sh "$d/jobs/$n.sh" > "slurm-$n.out" 2>&1
    rc=$?
    echo "$n"
    exit "$rc"
  fi
done
(
  sh "$d/jobs/$n.sh" > "slurm-$n.out" 2>&1
  rc=$?
  echo "$rc" > "$d/jobs/$n.exit"
  case "$rc" in 42 | 45 | 46) touch "$d/jobs/$n.purged" ;; esac
) < /dev/null > /dev/null 2>&1 &
echo "$n"
"#;

/// Shows the jobs: a job that exited 43 ran out of time, and one that exited 44
/// out of memory.
const SQUEUE: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "squeue $*" >> "$d/calls.txt"
for a in "$@"; do
  case "$a" in --jobs=*) ids="${a#--jobs=}" ;; esac
done
for id in $(echo "$ids" | tr , ' '); do
  if [ -e "$d/jobs/$id.purged" ]; then
    continue
  elif [ -e "$d/jobs/$id.exit" ]; then
    rc="$(cat "$d/jobs/$id.exit")"
    case "$rc" in
      0) echo "$id|COMPLETED|0:0|node1|None" ;;
      43) echo "$id|TIMEOUT|0:15|node1|TimeLimit" ;;
      44) echo "$id|OUT_OF_MEMORY|0:125|node1|None" ;;
      *) echo "$id|FAILED|$rc:0|node1|NonZeroExitCode" ;;
    esac
  else
    echo "$id|RUNNING|0:0|node1|None"
  fi
done
"#;

const SACCT: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "sacct $*" >> "$d/calls.txt"
for a in "$@"; do
  case "$a" in --jobs=*) ids="${a#--jobs=}" ;; esac
done
case "$*" in
  # what a job used
  *MaxRSS*) echo "$ids|||2"; echo "$ids.batch|2048K|00:01.250|2"; exit ;;
esac
for id in $(echo "$ids" | tr , ' '); do
  rc="$(cat "$d/jobs/$id.exit")"
  if [ "$rc" = 45 ]; then
    # the accounting never heard of it
    continue
  elif [ "$rc" = 46 ] && [ ! -e "$d/jobs/$id.asked" ]; then
    # the accounting hasn't heard yet that it ended
    touch "$d/jobs/$id.asked"
    echo "$id|RUNNING|0:0|node1"
  else
    echo "$id|FAILED|$rc:0|node1"
  fi
done
"#;

/// (also noting whether it leads a process group of its own)
const SCANCEL: &str = r#"#!/bin/sh
echo "scancel $*" >> "$(dirname "$0")/calls.txt"
[ "$(ps -o pgid= -p $$ | tr -d ' ')" = $$ ] && echo "scancel" >> "$(dirname "$0")/apart.txt"
"#;

/// As in tests/singularity.rs: `exec [--pwd DIR | --bind HOST:CONTAINER[:ro] |
/// --env NAME=VALUE]... IMAGE COMMAND...` runs COMMAND in the host directory
/// bound to DIR.
const SINGULARITY: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/calls.txt"
case "$1" in
  --version)
    echo "fake singularity 1.0"
    ;;
  pull)
    echo sif > "$2"
    ;;
  exec)
    shift
    while :; do
      case "$1" in
        --pwd) pwd="$2" ;;
        --env) ;;
        --bind)
          bind="$2"
          case "$bind" in *:ro) bind="${bind%:ro}" ;; esac
          if [ "${bind#*:}" = "$pwd" ]; then
            dir="${bind%%:*}"
          fi
          ;;
        *) break ;;
      esac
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
    Array[Int] codes = [0, 0]
  }
  scatter (code in codes) {
    call hello { input: code = code }
  }
  output {
    Array[String] greetings = hello.greeting
  }
}

task hello {
  input {
    Int code
  }
  command <<<
    echo "hello $GREETING from $(basename "$PWD")"
    exit ~{code}
  >>>
  output {
    String greeting = read_string(stdout())
  }
  runtime {
    docker: "ubuntu:22.04"
    cpu: 2
    memory: "1 GiB"
    time_minutes: 5
    slurm_partition: "short"
  }
}
"#;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("slurm-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("w.wdl"), WDL).unwrap();
    for (name, script) in [
        ("sbatch", SBATCH),
        ("squeue", SQUEUE),
        ("sacct", SACCT),
        ("scancel", SCANCEL),
        ("singularity", SINGULARITY),
    ] {
        let path = dir.join("bin").join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn run(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let path = format!("{}:/usr/bin:/bin", dir.join("bin").display());
    Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir)
        .env("MINIWDL__SINGULARITY__RUN_OPTIONS", "[]")
        .env("MINIWDL__SLURM__EXTRA_ARGS", "--qos 'high priority'")
        .env("MINIWDL__TASK_RUNTIME__ENV", r#"{"GREETING": "it's me"}"#)
        .envs(env.iter().copied())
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

fn calls(dir: &Path, command: &str) -> Vec<String> {
    read(dir.join("bin/calls.txt"))
        .lines()
        .filter(|l| l.starts_with(command))
        .map(str::to_string)
        .collect()
}

/// The `sacct` calls asking how jobs ended (not what they used).
fn job_queries(dir: &Path) -> Vec<String> {
    calls(dir, "sacct")
        .into_iter()
        .filter(|c| !c.contains("MaxRSS"))
        .collect()
}

fn call_dir(dir: &Path, call: &str) -> PathBuf {
    dir.join("runs/_LAST").join(call).canonicalize().unwrap()
}

#[test]
fn slurm_singularity() {
    let dir = scratch_dir("singularity");
    let out = run(
        &dir,
        &[("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_singularity")],
        &["--verbose"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outputs = read(dir.join("out.json"));
    assert!(
        outputs.contains("\"hello it's me from work\",\n      \"hello it's me from work\""),
        "{outputs}"
    );

    // the image is pulled once, to a directory in the current one
    let pulls = calls(&dir, "pull");
    let cache = dir
        .canonicalize()
        .unwrap()
        .join("miniwdl_singularity_cache");
    assert_eq!(
        pulls,
        [format!(
            "pull {}/docker___ubuntu_22.04.sif docker://ubuntu:22.04",
            cache.display()
        )]
    );

    let sbatch = calls(&dir, "sbatch");
    assert_eq!(sbatch.len(), 2, "{sbatch:?}");
    assert!(
        sbatch.contains(
            &"sbatch --parsable --job-name call-hello-0 --ntasks 1 --partition short \
              --cpus-per-task 2 --mem 1024M --time 5 --qos high priority"
                .to_string()
        ),
        "{sbatch:?}"
    );
    // the job runs `singularity exec` from the call's directory, where its
    // output goes, and what sbatch printed is in slurm_singularity.log.txt
    let call = call_dir(&dir, "call-hello-0");
    let job = read(call.join("slurm_singularity.log.txt"));
    let job = job.trim_end();
    let script = read(dir.join(format!("bin/jobs/{job}.sh")));
    assert!(
        script.starts_with(
            "#!/bin/sh\nexec singularity exec --pwd /mnt/miniwdl_task_container/work --bind "
        ),
        "{script}"
    );
    assert_eq!(
        read(call.join(format!("slurm-{job}.out"))),
        "fake singularity running\n"
    );
    assert!(read(call.join("command")).starts_with("export GREETING='it'\"'\"'s me'\n"));
    let log = read(call.join("task.log"));
    assert!(
        log.contains(
            "effective runtime :: docker: \"ubuntu:22.04\", cpu: 2, memory_reservation: 1073741824, \
             time_minutes: 5, slurm_partition: \"short\""
        ),
        "{log}"
    );
    assert!(!log.contains("ignored runtime settings"), "{log}");
    assert!(log.contains("Slurm invocation: sbatch --parsable"), "{log}");
    // the event stream has the job
    let events = read(dir.join("runs/_LAST/.ugc/events.jsonl"));
    assert!(
        events.contains(&format!(
            "\"call\": \"call-hello-0\", \"state\": \"PENDING\", \"attempt\": 1, \"job\": \"{job}\""
        )),
        "{events}"
    );
    // the jobs were followed with squeue
    assert!(calls(&dir, "squeue")[0].starts_with("squeue --noheader --states=all --user="));
    assert!(job_queries(&dir).is_empty());
    // and what they used with sacct, once each
    let used = calls(&dir, "sacct");
    assert_eq!(used.len(), 2, "{used:?}");
    assert!(used[0].contains("--format=JobIDRaw,MaxRSS,TotalCPU,ElapsedRaw"));
    assert!(
        events.contains(
            "\"attempt\": 1, \"wall_seconds\": 2.0, \"cpu_seconds\": 1.25, \"peak_memory_bytes\": 2097152, \"source\": \"sacct\""
        ),
        "{events}"
    );
}

/// `[slurm] scratch_env`: the job's scratch directory on the node, which only
/// the job script can find, is bound into the container with TMPDIR set to it.
#[test]
fn node_scratch() {
    let dir = scratch_dir("scratch");
    let scratch = dir.join("node scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let scratch = scratch.to_str().unwrap();
    // (a directory in memory doesn't count: say so of this one, if it is)
    let kind = Command::new("stat")
        .args(["-f", "-c", "%T", scratch])
        .output()
        .unwrap();
    let in_memory = String::from_utf8_lossy(&kind.stdout).trim() == "tmpfs";
    let backend = ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_singularity");
    let configured = ("MINIWDL__SLURM__SCRATCH_ENV", "JOB_SCRATCH");
    let job_output = |dir: &Path| {
        let call = call_dir(dir, "call-hello-0");
        let name = std::fs::read_dir(&call)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .find(|n| n.starts_with("slurm-") && n.ends_with(".out"))
            .unwrap();
        read(call.join(name))
    };

    // where the node has one
    let out = run(&dir, &[backend, configured, ("JOB_SCRATCH", scratch)], &[]);
    assert_eq!(out.status.code(), Some(0));
    let execs = calls(&dir, "exec");
    let bound = format!("exec --bind {scratch}:/mnt/scratch --env TMPDIR=/mnt/scratch --pwd ");
    let said = job_output(&dir);
    if in_memory {
        assert!(said.contains("is tmpfs, memory)"), "{said}");
        assert!(!execs[0].contains("/mnt/scratch"), "{execs:?}");
    } else {
        assert!(execs.iter().all(|e| e.starts_with(&bound)), "{execs:?}");
        assert!(
            said.contains(&format!(
                "[ugc-wdl] scratch: {scratch} -> /mnt/scratch (TMPDIR)\n"
            )),
            "{said}"
        );
    }

    // and where it has none, the task runs as without the setting
    let dir = scratch_dir("no-scratch");
    let out = run(&dir, &[backend, configured], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        calls(&dir, "exec")
            .iter()
            .all(|e| e.starts_with("exec --pwd "))
    );
    let said = job_output(&dir);
    assert!(
        said.contains("[ugc-wdl] scratch: none (JOB_SCRATCH is unset)\n"),
        "{said}"
    );

    // a name that isn't one is refused before anything runs
    let dir = scratch_dir("bad-scratch");
    let out = run(
        &dir,
        &[backend, ("MINIWDL__SLURM__SCRATCH_ENV", "$TMPDIR")],
        &[],
    );
    assert_ne!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[slurm] scratch_env should be the name of an environment variable"),
        "{stderr}"
    );
    assert!(!dir.join("bin/calls.txt").exists() || calls(&dir, "sbatch").is_empty());
}

#[test]
fn slurm_local_with_wait() {
    let dir = scratch_dir("local");
    let out = run(
        &dir,
        &[
            ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local"),
            ("MINIWDL__SLURM__WAIT", "true"),
        ],
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outputs = read(dir.join("out.json"));
    assert!(outputs.contains("\"hello it's me from work\""), "{outputs}");
    let sbatch = calls(&dir, "sbatch");
    assert!(
        sbatch
            .iter()
            .all(|s| s.starts_with("sbatch --wait --parsable --job-name call-hello-")),
        "{sbatch:?}"
    );
    // without a container: no image, and the job runs the command in the
    // working directory
    assert!(calls(&dir, "pull").is_empty());
    assert!(calls(&dir, "squeue").is_empty());
    let call = call_dir(&dir, "call-hello-1-0");
    let job = read(call.join("slurm_local.log.txt"));
    let script = read(dir.join(format!("bin/jobs/{}.sh", job.trim_end())));
    let c = call.display();
    assert_eq!(
        script,
        format!(
            "#!/bin/sh\ncd {c}/work || exit 1\nexport GREETING='it'\"'\"'s me'\n\
             exec /bin/bash {c}/command >> {c}/stdout.txt 2>> {c}/stderr.txt\n"
        )
    );
}

#[test]
fn failures() {
    let dir = scratch_dir("failures");
    let backend = ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local");
    let error = |codes: &[i64]| {
        let args: Vec<String> = codes.iter().map(|c| format!("codes={c}")).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(&dir, &[backend], &args);
        assert!(!out.status.success());
        read(dir.join("out.json"))
    };

    // the job failed
    let e = error(&[0, 3]);
    assert!(e.contains(r#""error": "CommandFailed""#), "{e}");
    assert!(e.contains(r#""exit_status": 3"#), "{e}");

    // squeue no longer shows it, but sacct does
    let e = error(&[42]);
    assert!(e.contains(r#""exit_status": 42"#), "{e}");
    assert_eq!(job_queries(&dir).len(), 1);

    // Slurm stopped it
    let e = error(&[43]);
    assert!(e.contains(r#""exit_status": 1"#), "{e}");
    assert!(e.contains(r#""slurm_state": "TIMEOUT""#), "{e}");
    let log = read(dir.join("runs/_LAST/call-hello-0/task.log"));
    assert!(
        log.contains(r#"WARNING Slurm job ended :: job: "#)
            && log.contains(r#", state: "TIMEOUT", exit_code: "0:15", reason: "TimeLimit""#),
        "{log}"
    );
}

/// What sbatch prints besides the job's ID doesn't hide the ID.
#[test]
fn a_note_from_sbatch() {
    let dir = scratch_dir("note");
    let out = run(
        &dir,
        &[
            ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local"),
            ("FAKE_SBATCH", "note"),
        ],
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outputs = read(dir.join("out.json"));
    assert!(outputs.contains("\"hello it's me from work\""), "{outputs}");
    let log = read(call_dir(&dir, "call-hello-0").join("slurm_local.log.txt"));
    assert!(log.starts_with("sbatch: NOTE: "), "{log}");
}

/// A job that sbatch didn't submit fails as its command failing would (which is
/// what miniwdl-slurm makes of it), whatever exit statuses the task accepts.
#[test]
fn a_refused_submission() {
    let dir = scratch_dir("refused");
    let any = WDL.replace("time_minutes: 5", "time_minutes: 5\n    returnCodes: \"*\"");
    assert_ne!(any, WDL);
    std::fs::write(dir.join("w.wdl"), any).unwrap();
    let out = run(
        &dir,
        &[
            ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local"),
            ("FAKE_SBATCH", "refuse"),
        ],
        &["codes=0"],
    );
    assert_eq!(out.status.code(), Some(1));
    let e = read(dir.join("out.json"));
    assert!(e.contains(r#""error": "CommandFailed""#), "{e}");
    assert!(e.contains(r#""exit_status": 1"#), "{e}");
    assert!(!e.contains("slurm_job"), "{e}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "task command failed with exit status 1, as sbatch couldn't submit the job: sbatch: \
             error: Batch job submission failed: Invalid partition name specified"
        ),
        "{stderr}"
    );
    assert!(calls(&dir, "squeue").is_empty());
}

/// Jobs that squeue stops showing before the accounting knows how they ended.
#[test]
fn jobs_squeue_forgot() {
    let dir = scratch_dir("forgot");
    let backend = ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local");

    // sacct says the job is running, then that it failed
    let out = run(&dir, &[backend], &["codes=46"]);
    assert!(!out.status.success());
    let e = read(dir.join("out.json"));
    assert!(e.contains(r#""exit_status": 46"#), "{e}");
    assert_eq!(job_queries(&dir).len(), 2);
    let log = read(dir.join("runs/_LAST/call-hello-0/task.log"));
    assert!(
        log.contains("WARNING squeue no longer shows Slurm job 101, and sacct says it's RUNNING"),
        "{log}"
    );
    assert!(calls(&dir, "scancel").is_empty());

    // sacct doesn't know the job either: it's cancelled in case it's still there
    let out = run(&dir, &[backend], &["codes=45"]);
    assert!(!out.status.success());
    let e = read(dir.join("out.json"));
    assert!(
        e.contains("lost track of Slurm job 102: neither squeue nor sacct shows it"),
        "{e}"
    );
    assert_eq!(calls(&dir, "scancel"), ["scancel 102"]);
    // not in the runner's process group, where a Ctrl-C would end it too
    assert_eq!(read(dir.join("bin/apart.txt")), "scancel\n");
}

const OOM_ONCE: &str = r#"version 1.1

task grow {
  command <<<
    if [ -e ../ran-out ]; then exit 0; fi
    touch ../ran-out
    exit 44
  >>>
  runtime {
    memory: "1 GiB"
    maxRetries: 1
  }
}
"#;

#[test]
fn retry_with_more_memory() {
    let dir = scratch_dir("memory");
    std::fs::write(dir.join("w.wdl"), OOM_ONCE).unwrap();
    let out = run(
        &dir,
        &[
            ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local"),
            ("MINIWDL__TASK_RUNTIME__MEMORY_RETRY_MULTIPLIER", "2"),
        ],
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let mems: Vec<String> = calls(&dir, "sbatch")
        .iter()
        .map(|s| {
            let words: Vec<&str> = s.split_whitespace().collect();
            let i = words.iter().position(|w| *w == "--mem").expect("--mem");
            words[i + 1].to_string()
        })
        .collect();
    assert_eq!(mems, ["1024M", "2048M"]);
    assert!(
        stderr.contains(
            "out of memory; the retry asks for more :: memory: 1073741824, retry_memory: 2147483648"
        ),
        "{stderr}"
    );
    let events = read(dir.join("runs/_LAST/.ugc/events.jsonl"));
    assert!(
        events.contains("\"state\": \"RETRYING\", \"attempt\": 1, \"out_of_memory\": true, \"memory_bytes\": 2147483648"),
        "{events}"
    );

    // without the setting, the retry asks for the same
    let dir = scratch_dir("memory-same");
    std::fs::write(dir.join("w.wdl"), OOM_ONCE).unwrap();
    let out = run(
        &dir,
        &[("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local")],
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    let sbatch = calls(&dir, "sbatch");
    assert_eq!(sbatch.len(), 2);
    assert!(
        sbatch.iter().all(|s| s.contains("--mem 1024M")),
        "{sbatch:?}"
    );
}

const TIMEOUT_TWICE: &str = r#"version 1.1

task slow {
  command <<<
    n=$(cat ../tries 2> /dev/null || echo 0)
    echo $((n + 1)) > ../tries
    if [ "$n" -ge 2 ]; then exit 0; fi
    exit 43
  >>>
  runtime {
    time_minutes: 10
    maxRetries: 2
  }
}
"#;

fn times(dir: &Path) -> Vec<String> {
    calls(dir, "sbatch")
        .iter()
        .map(|s| {
            let words: Vec<&str> = s.split_whitespace().collect();
            let i = words.iter().position(|w| *w == "--time").expect("--time");
            words[i + 1].to_string()
        })
        .collect()
}

/// `[slurm] time_retry_multiplier`: a job ended for its time limit is
/// submitted again asking for more, up to `time_minutes_max`.
#[test]
fn retry_with_more_time() {
    let dir = scratch_dir("time");
    std::fs::write(dir.join("w.wdl"), TIMEOUT_TWICE).unwrap();
    let out = run(
        &dir,
        &[
            ("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local"),
            ("MINIWDL__SLURM__TIME_RETRY_MULTIPLIER", "3"),
            ("MINIWDL__SLURM__TIME_MINUTES_MAX", "45"),
        ],
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    // three times ten, then the maximum where three times thirty would pass it
    assert_eq!(times(&dir), ["10", "30", "45"]);
    assert!(
        stderr.contains(
            "out of time; the retry asks for more :: time_minutes: 10, retry_time_minutes: 30"
        ),
        "{stderr}"
    );
    let events = read(dir.join("runs/_LAST/.ugc/events.jsonl"));
    assert!(
        events.contains(
            "\"state\": \"RETRYING\", \"attempt\": 1, \"timed_out\": true, \"time_minutes\": 30"
        ),
        "{events}"
    );
    assert!(
        events.contains("\"attempt\": 2, \"timed_out\": true, \"time_minutes\": 45"),
        "{events}"
    );

    // without the setting, the retries ask for the same, as miniwdl-slurm's do
    let dir = scratch_dir("time-same");
    std::fs::write(dir.join("w.wdl"), TIMEOUT_TWICE).unwrap();
    let out = run(
        &dir,
        &[("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "slurm_local")],
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(times(&dir), ["10", "10", "10"]);
}
