//! The task hook: a program of the user's (`[task_runtime] hook`) that is run
//! for each task once its runtime section is evaluated, and may change the
//! task's resources and scheduler settings. It stands where miniwdl has its
//! task plugins, which are Python and so can't be loaded here: after the
//! values are clamped to the host's limits and after the call cache has been
//! looked in, so that what it changes is never part of a cache key.
//!
//! The hook is given one JSON object on its standard input:
//!
//! ```json
//! {"hook": "task", "version": 1,
//!  "task": "align", "call": "call-align-3", "call_path": "call-sample-0/call-align-3",
//!  "run_dir": "/runs/.../call-align-3", "attempt": 1,
//!  "runtime": {"cpu": 8, "memory_reservation": 17179869184, "docker": "...", ...},
//!  "limits": {"cpu": null, "mem_bytes": null},
//!  "config": {"scheduler": {"task_concurrency": "50", ...}, "my_section": {...}}}
//! ```
//!
//! `runtime` has miniwdl's names for the values (those of its
//! `TaskContainer.runtime_values`, and the miniwdl-slurm plugin's). `limits`
//! are the host's, or null where there are none (on a cluster). `config` is
//! every option that has a value, as text, with the environment's and the
//! command line's applied.
//!
//! With `[task_runtime] hook_retries` the hook is asked again before each
//! retry: `attempt` is then 2 or more, `runtime` has the values the retry
//! would run with, and `previous` says how the attempt before it ended:
//!
//! ```json
//! "previous": {"error": "CommandFailed", "exit_status": 1, "slurm_job": "4711",
//!              "slurm_state": "TIMEOUT", "timed_out": true, "out_of_memory": false}
//! ```
//!
//! It answers with one JSON object on its standard output, or nothing:
//!
//! ```json
//! {"runtime": {"cpu": 16, "slurm_partition": "long", "gpuType": null},
//!  "log": [{"level": "notice", "message": "resource policy applied",
//!           "fields": {"summary": "cpu 8 -> 16"}}]}
//! ```
//!
//! Each member of `runtime` replaces that value (null takes it away), and each
//! record of `log` goes to the task's log as a line of the runner's own. An
//! exit status other than zero fails the task with what the hook printed on
//! its standard error. Before a retry it may also answer `"retry": false`
//! (with a `"reason"`): the task then fails with the error of the attempt
//! before, as it would have with no retries left.

use std::process::{Command, Stdio};

use ugc_wdl_lang::json::Json;

use super::backend::{Reporter, prepare};
use super::container::{HostLimits, RuntimeValues};
use super::error::RunError;
use super::log::{Level, Msg};
use super::settings::Settings;

/// What to tell the hook about a task.
pub struct Subject<'a> {
    pub task: &'a str,
    pub call: &'a str,
    pub call_path: &'a str,
    pub run_dir: &'a str,
    pub runtime: &'a RuntimeValues,
    pub limits: HostLimits,
    /// The attempt the task is about to make, from 1.
    pub attempt: u32,
    /// Before a retry: how the attempt before it ended (the members of its
    /// error's JSON, and whether it ran out of memory or of time).
    pub previous: Option<Vec<(String, Json)>>,
}

/// The hook's input for a task.
pub fn request(subject: &Subject, settings: &Settings) -> String {
    let text = |s: &str| Json::Str(s.to_string());
    let limit = |n: i64| match n {
        i64::MAX => Json::Null,
        n => Json::Int(n),
    };
    let config = settings
        .all_options
        .iter()
        .map(|(section, options)| {
            let options = options.iter().map(|(k, v)| (k.clone(), text(v))).collect();
            (section.clone(), Json::Object(options))
        })
        .collect();
    Json::Object(vec![
        ("hook".into(), text("task")),
        ("version".into(), Json::Int(1)),
        ("task".into(), text(subject.task)),
        ("call".into(), text(subject.call)),
        ("call_path".into(), text(subject.call_path)),
        ("run_dir".into(), text(subject.run_dir)),
        ("attempt".into(), Json::Int(subject.attempt.into())),
        (
            "previous".into(),
            subject.previous.clone().map_or(Json::Null, Json::Object),
        ),
        ("runtime".into(), Json::Object(subject.runtime.log_fields())),
        (
            "limits".into(),
            Json::Object(vec![
                ("cpu".into(), limit(subject.limits.cpu)),
                ("mem_bytes".into(), limit(subject.limits.mem_bytes)),
            ]),
        ),
        ("config".into(), Json::Object(config)),
    ])
    .dumps(None)
}

/// Run the hook with `request` on a thread of its own (it's a program of the
/// user's, and may take its time), then send `Report::Hooked` with what it
/// printed. It stops with the run, as a pull of an image does.
pub fn run(argv: Vec<String>, request: String, reporter: Reporter) {
    std::thread::spawn(move || {
        let failed = |why: String| RunError::runtime(format!("task hook {}: {why}", argv[0]));
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).stderr(Stdio::piped());
        let result = match prepare(&mut cmd, Some(request.into_bytes()), None) {
            Err(e) => Err(failed(format!("couldn't run it: {e}"))),
            Ok(out) if !out.status.success() => {
                let said = String::from_utf8_lossy(&out.stderr);
                let status = match out.status.code() {
                    Some(code) => format!("exit status {code}"),
                    None => "ended by a signal".to_string(),
                };
                Err(failed(match said.trim() {
                    "" => status,
                    said => format!("{status}: {said}"),
                }))
            }
            Ok(out) => String::from_utf8(out.stdout)
                .map_err(|_| failed("its answer isn't UTF-8".to_string())),
        };
        reporter.hooked(result);
    });
}

/// What the hook answered: the runtime values to set, and lines for the log.
#[derive(Debug, Default)]
pub struct Answer {
    pub runtime: Vec<(String, Json)>,
    pub log: Vec<(Level, Msg)>,
    /// `"retry": false`: the task isn't to be retried, and why (`"reason"`).
    pub no_retry: Option<String>,
}

/// Read the hook's answer.
pub fn answer(printed: &str) -> Result<Answer, String> {
    if printed.trim().is_empty() {
        return Ok(Answer::default());
    }
    let wrong = |what: &str| format!("its answer {what}");
    let Json::Object(members) =
        Json::loads(printed).map_err(|e| wrong(&format!("isn't JSON ({e})")))?
    else {
        return Err(wrong("isn't a JSON object"));
    };
    let mut answer = Answer::default();
    let mut reason = String::new();
    for (name, value) in members {
        match (name.as_str(), value) {
            ("retry", Json::Bool(retry)) => {
                if !retry {
                    answer.no_retry = Some(String::new());
                }
            }
            ("retry", _) => return Err(wrong("has a \"retry\" that isn't true or false")),
            ("reason", Json::Str(r)) => reason = r,
            ("runtime", Json::Object(values)) => answer.runtime = values,
            ("log", Json::Array(records)) => {
                for record in records {
                    answer.log.push(log_record(record).map_err(|e| wrong(&e))?);
                }
            }
            ("runtime", _) => return Err(wrong("has a \"runtime\" that isn't an object")),
            ("log", _) => return Err(wrong("has a \"log\" that isn't an array")),
            // (room for later versions of either side)
            _ => {}
        }
    }
    if answer.no_retry.is_some() {
        answer.no_retry = Some(reason);
    }
    Ok(answer)
}

fn log_record(record: Json) -> Result<(Level, Msg), String> {
    let Json::Object(members) = record else {
        return Err("has a log record that isn't an object".into());
    };
    let (mut level, mut message, mut fields) = (Level::Info, None, Vec::new());
    for (name, value) in members {
        match (name.as_str(), value) {
            ("level", Json::Str(l)) => {
                level = match l.to_ascii_lowercase().as_str() {
                    "debug" => Level::Debug,
                    "verbose" => Level::Verbose,
                    "info" => Level::Info,
                    "notice" => Level::Notice,
                    "warning" => Level::Warning,
                    "error" => Level::Error,
                    other => return Err(format!("has a log record of the unknown level {other}")),
                }
            }
            ("message", Json::Str(m)) => message = Some(m),
            ("fields", Json::Object(f)) => fields = f,
            _ => {}
        }
    }
    let message = message.ok_or("has a log record without a \"message\"")?;
    Ok((level, Msg::structured(message, fields)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        assert!(answer("").unwrap().runtime.is_empty());
        assert!(answer("  \n").unwrap().log.is_empty());
        let a = answer(
            r#"{"runtime": {"cpu": 16, "gpuType": null},
                "log": [{"level": "NOTICE", "message": "policy applied", "fields": {"n": 1}},
                        {"message": "plain"}],
                "later": true}"#,
        )
        .unwrap();
        assert_eq!(
            a.runtime,
            [
                ("cpu".to_string(), Json::Int(16)),
                ("gpuType".to_string(), Json::Null)
            ]
        );
        assert_eq!(a.log.len(), 2);
        assert_eq!(a.log[0].0, Level::Notice);
        assert_eq!(a.log[0].1.text, "policy applied");
        assert_eq!(a.log[1].0, Level::Info);
        assert_eq!(a.no_retry, None);
        assert_eq!(
            answer(r#"{"retry": true, "reason": "x"}"#)
                .unwrap()
                .no_retry,
            None
        );
        assert_eq!(
            answer(r#"{"reason": "at the partition's limit", "retry": false}"#)
                .unwrap()
                .no_retry,
            Some("at the partition's limit".to_string())
        );
        assert_eq!(
            answer(r#"{"retry": false}"#).unwrap().no_retry,
            Some(String::new())
        );
        assert_eq!(
            answer(r#"{"retry": "no"}"#).unwrap_err(),
            "its answer has a \"retry\" that isn't true or false"
        );
        for (bad, why) in [
            ("[]", "its answer isn't a JSON object"),
            (
                r#"{"runtime": 1}"#,
                "its answer has a \"runtime\" that isn't an object",
            ),
            (
                r#"{"log": [{"level": "loud", "message": "x"}]}"#,
                "its answer has a log record of the unknown level loud",
            ),
            (
                r#"{"log": [{}]}"#,
                "its answer has a log record without a \"message\"",
            ),
        ] {
            assert_eq!(answer(bad).unwrap_err(), why, "{bad}");
        }
        assert!(
            answer("{")
                .unwrap_err()
                .starts_with("its answer isn't JSON (")
        );
    }

    #[test]
    fn runtime_values_by_name() {
        let mut values = RuntimeValues::default();
        for (key, value) in [
            ("cpu", Json::Int(16)),
            ("memory_reservation", Json::Int(1 << 30)),
            ("time_minutes", Json::Int(90)),
            ("slurm_partition", Json::Str("long".into())),
            ("gpuType", Json::Str("l40s".into())),
        ] {
            values.set(key, &value).unwrap();
        }
        assert_eq!(values.cpu, Some(16));
        assert_eq!(values.slurm.time_minutes, Some(90));
        assert_eq!(values.slurm.partition.as_deref(), Some("long"));
        values.set("gpuType", &Json::Null).unwrap();
        assert_eq!(values.slurm.gpu_type, None);
        assert_eq!(
            values.set("cpu", &Json::Int(0)).unwrap_err(),
            "cpu should be an integer of at least 1"
        );
        assert_eq!(
            values.set("slurm_partition", &Json::Int(1)).unwrap_err(),
            "slurm_partition should be a string that isn't empty"
        );
        assert_eq!(
            values.set("returnCodes", &Json::Int(1)).unwrap_err(),
            "returnCodes isn't a runtime value that can be changed"
        );
    }
}
