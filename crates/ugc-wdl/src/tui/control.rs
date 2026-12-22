//! Requests to the runner, through its control directory (`.ugc/control/`),
//! which it checks about once a second. That works from any machine that sees
//! the run directory, unlike a signal. And when the runner has died, cancelling
//! its Slurm jobs directly.

use std::fs;
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use super::model::{local_host, now};

static SENT: AtomicU64 = AtomicU64::new(0);

/// Ask the runner to cancel a call (by its run directory, relative to the
/// run's), or with `None`, the whole run. The request file's name.
pub fn request_cancel(run_dir: &str, call: Option<&str>) -> io::Result<String> {
    let dir = py::join(run_dir, ".ugc/control");
    fs::create_dir_all(&dir)?;
    let n = SENT.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "cancel-{}-{}-{n}.json",
        (now() * 1000.0) as u64,
        std::process::id()
    );
    let mut members = vec![("action".to_string(), Json::Str("cancel".into()))];
    if let Some(call) = call {
        members.push(("call".into(), Json::Str(call.to_string())));
    }
    members.push(("from".into(), Json::Str(local_host())));
    members.push(("pid".into(), Json::Int(std::process::id().into())));
    // (the runner skips names that start with a dot, so it never reads half a
    // request)
    let tmp = py::join(&dir, &format!(".{name}"));
    fs::write(&tmp, format!("{}\n", Json::Object(members).dumps(None)))?;
    fs::rename(&tmp, py::join(&dir, &name))?;
    Ok(name)
}

/// The `scancel` command line for some jobs.
pub fn scancel_command(jobs: &[String], cluster: Option<&str>) -> Vec<String> {
    let mut argv = vec!["scancel".to_string()];
    if let Some(c) = cluster {
        argv.push(format!("--clusters={c}"));
    }
    argv.extend(jobs.iter().cloned());
    argv
}

/// Run `scancel`; what it said, or why it failed.
pub fn scancel(jobs: &[String], cluster: Option<&str>) -> Result<String, String> {
    let argv = scancel_command(jobs, cluster);
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| format!("couldn't run scancel: {e}"))?;
    let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        Err(if text.is_empty() {
            format!("scancel failed ({})", out.status)
        } else {
            text
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ugc_wdl_core::runtime::events::{Cancel, Events};

    #[test]
    fn the_runner_reads_our_requests() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-control-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let dir = dir.to_str().unwrap().to_string();
        fs::create_dir_all(&dir).unwrap();
        let mut events = Events::open(&dir);
        let first = request_cancel(&dir, Some("call-a/call-b-3")).unwrap();
        request_cancel(&dir, None).unwrap();
        assert!(first.starts_with("cancel-") && first.ends_with(".json"));
        assert_eq!(
            events.poll_control(),
            [
                Cancel {
                    call: Some("call-a/call-b-3".into())
                },
                Cancel { call: None }
            ]
        );
        assert!(events.poll_control().is_empty());
        let log = fs::read_to_string(py::join(&dir, ".ugc/events.jsonl")).unwrap();
        assert!(log.contains(&format!("\"file\": \"{first}\"")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scancel_command_lines() {
        assert_eq!(
            scancel_command(&["1".into(), "2".into()], Some("c1")),
            ["scancel", "--clusters=c1", "1", "2"]
        );
    }
}
