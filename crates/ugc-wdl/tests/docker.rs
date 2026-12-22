//! `ugc-wdl run` with the Docker backend, using a stand-in for the `docker`
//! command that runs commands on this host, so these tests need no Docker.
//! How runs compare with miniwdl's is checked with Docker, by the comparisons
//! that are made before a release.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Records its arguments in calls.txt next to it, and what it was run with in
/// its environment by `create` in create-env.txt.
///
/// - `image inspect` knows an image once `pull` has pulled it; the first pull
///   of `flaky:1` fails.
/// - `create` notes the host directory bound as the container's working
///   directory and what to run there: what follows the image, after the
///   image's entrypoint unless `--entrypoint` names another. The image
///   `entry:1` has the entrypoint `echo`.
/// - `wait` runs that, and prints its exit status; with `FAKE_DOCKER=oom` it
///   says 137 instead, `logs` fails and `inspect` says the container was
///   killed for memory.
const FAKE: &str = r#"#!/bin/sh
here="$(dirname "$0")"
echo "$*" >> "$here/calls.txt"
known() { echo "$here/image-$(echo "$1" | tr '/:' '__')"; }
case "$1" in
  info)
    echo '{"NCPU": 4, "MemTotal": 8000000000}'
    ;;
  image)
    if [ -e "$(known "$5")" ]; then
      echo '{"Id": "sha256:0123", "RepoDigests": []}'
    else
      echo "Error: No such image: $5" >&2
      exit 1
    fi
    ;;
  pull)
    if [ "$3" = flaky:1 ] && [ ! -e "$here/tried" ]; then
      : > "$here/tried"
      echo "error pulling image: connection reset by peer" >&2
      exit 1
    fi
    : > "$(known "$3")"
    ;;
  create)
    env > "$here/create-env.txt"
    shift
    entrypoint=
    work=
    while [ $# -gt 0 ]; do
      case "$1" in
        --mount)
          case "$2" in
            *,target=*/work) work="${2#type=bind,source=}"; work="${work%%,target=*}" ;;
          esac
          shift 2 ;;
        --entrypoint) entrypoint="$2"; shift 2 ;;
        --name|--label|--workdir|-e|--user|--group-add|--cpus|--memory|--memory-reservation|--network|--cap-add)
          shift 2 ;;
        *) break ;;
      esac
    done
    image="$1"
    shift
    if [ -z "$entrypoint" ] && [ "$image" = entry:1 ]; then
      entrypoint=echo
    fi
    echo "$work" > "$here/c1.dir"
    {
      [ -n "$entrypoint" ] && printf '%s\n' "$entrypoint"
      for a in "$@"; do printf '%s\n' "$a"; done
    } > "$here/c1.argv"
    echo c1
    ;;
  wait)
    if [ "$FAKE_DOCKER" = oom ]; then
      echo 137
      exit 0
    fi
    cd "$(cat "$here/$2.dir")" || exit 1
    # (one argument a line, which none of them has more of)
    set --
    while IFS= read -r a; do set -- "$@" "$a"; done < "$here/c1.argv"
    "$@" > "$here/$2.log" 2>&1
    echo $?
    ;;
  logs)
    [ "$FAKE_DOCKER" = oom ] && exit 1
    cat "$here/$2.log"
    ;;
  inspect)
    if [ "$FAKE_DOCKER" = oom ]; then
      echo '{"Error": "", "OOMKilled": true}'
    else
      echo '{"Error": "", "OOMKilled": false}'
    fi
    ;;
esac
"#;

const WDL: &str = r#"version 1.1

task hello {
  input {
    String image = "ubuntu:22.04"
    Int retries = 0
  }
  command <<<
    echo "hello $GREETING from $DOCKER_HOST"
  >>>
  output {
    String greeting = read_string(stdout())
  }
  runtime {
    docker: image
    maxRetries: retries
    memory: "1 GiB"
  }
}
"#;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("docker-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("t.wdl"), WDL).unwrap();
    let fake = dir.join("bin/docker");
    std::fs::write(&fake, FAKE).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn run(dir: &Path, fake: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .env("PATH", format!("{}/bin:/usr/bin:/bin", dir.display()))
        .env("HOME", dir)
        .env("FAKE_DOCKER", fake)
        .env("MINIWDL__SCHEDULER__CONTAINER_BACKEND", "docker")
        .env("MINIWDL__FILE_IO__CHOWN", "false")
        .env(
            "MINIWDL__TASK_RUNTIME__ENV",
            r#"{"GREETING": "it's me", "DOCKER_HOST": "tcp://the.task:1"}"#,
        )
        .current_dir(dir)
        .args(["run", "t.wdl"])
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

/// The command runs in place of the image's entrypoint, not as its
/// arguments; and a variable of the task's that the `docker` command reads
/// for itself goes to the container without going through `docker`'s own
/// environment.
#[test]
fn entrypoint_and_environment() {
    let dir = scratch_dir("entry");
    let out = run(&dir, "", &["image=entry:1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let create = &calls(&dir, "create")[0];
    assert!(
        create.contains(" --entrypoint /bin/sh entry:1 -c "),
        "{create}"
    );
    // (the stand-in runs the command on this host with the runner's
    // environment, so what the container would be given isn't in it)
    let outputs = read(dir.join("out.json"));
    assert!(
        outputs.contains("\"hello.greeting\": \"hello "),
        "{outputs}"
    );

    assert!(
        create.contains(" -e DOCKER_HOST=tcp://the.task:1 "),
        "{create}"
    );
    assert!(create.contains(" -e GREETING "), "{create}");
    assert!(!create.contains("it's me"), "{create}");
    let client = read(dir.join("bin/create-env.txt"));
    assert!(client.contains("GREETING=it's me\n"), "{client}");
    assert!(
        !client.lines().any(|l| l.starts_with("DOCKER_HOST=")),
        "{client}"
    );
}

/// A pull that failed is tried again by the task's next attempt, instead of
/// failing it at once with what the first attempt was told.
#[test]
fn pull_tried_again() {
    let dir = scratch_dir("pull");
    let out = run(&dir, "", &["image=flaky:1", "retries=1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(calls(&dir, "pull").len(), 2);
    assert_eq!(stderr.matches("failed task will be retried").count(), 1);

    // and without a retry, the run fails with the pull's error
    let dir = scratch_dir("pull-once");
    let out = run(&dir, "", &["image=flaky:1"]);
    assert_eq!(out.status.code(), Some(2));
    let error = read(dir.join("out.json"));
    assert!(error.contains("connection reset by peer"), "{error}");
}

/// A container killed for memory is reported as such when its counters can't
/// be read, so that the next attempt can ask for more.
#[test]
fn out_of_memory_without_logs() {
    let dir = scratch_dir("oom");
    let out = run(&dir, "oom", &[]);
    assert_eq!(out.status.code(), Some(137));
    let events = read(dir.join("runs/_LAST/.ugc/events.jsonl"));
    let usage: Vec<&str> = events
        .lines()
        .filter(|l| l.contains(r#""kind": "usage""#))
        .collect();
    assert_eq!(usage.len(), 1, "{events}");
    assert!(usage[0].contains(r#""out_of_memory": true"#), "{events}");
}
