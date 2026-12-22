//! The run's event stream, `.ugc/events.jsonl` in the top run directory: one
//! JSON object per line, for viewers such as `ugc-wdl tui` to follow a run
//! they didn't start. Also the control directory, `.ugc/control/`, where
//! viewers leave requests (so far, to cancel the run or a call).

use std::fs::{self, File};
use std::io::Write;
use std::sync::mpsc::{self, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;
use ugc_wdl_lang::typed::{Callee, Workflow, WorkflowNode};

use super::fs::epoch_seconds;

/// The states of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallState {
    /// Ready, waiting for a task slot.
    Queued,
    /// Waiting for its image or for CPUs and memory.
    Pending,
    Running,
    Done,
    /// Done without running: its outputs came from the call cache.
    Cached,
    Retrying,
    Failed,
    Cancelled,
}

impl CallState {
    pub fn name(self) -> &'static str {
        match self {
            CallState::Queued => "QUEUED",
            CallState::Pending => "PENDING",
            CallState::Running => "RUNNING",
            CallState::Done => "DONE",
            CallState::Cached => "CACHED",
            CallState::Retrying => "RETRYING",
            CallState::Failed => "FAILED",
            CallState::Cancelled => "CANCELLED",
        }
    }
}

/// A request from the control directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cancel {
    /// The call to cancel (its run directory, relative to the top one), or the
    /// whole run.
    pub call: Option<String>,
}

/// How often a run says that it's still going.
const HEARTBEAT: Duration = Duration::from_secs(5);

/// The stream's file, which the driver writes and the thread of heartbeats
/// too.
struct Stream {
    file: File,
    seq: u64,
}

impl Stream {
    fn emit(&mut self, kind: &str, call: Option<&str>, fields: Vec<(String, Json)>) {
        self.seq += 1;
        let mut members = vec![
            ("seq".to_string(), Json::Int(self.seq as i64)),
            (
                "time".to_string(),
                Json::Float((epoch_seconds() * 1000.0).round() / 1000.0),
            ),
            ("kind".to_string(), Json::Str(kind.to_string())),
        ];
        if let Some(call) = call {
            members.push(("call".to_string(), Json::Str(call.to_string())));
        }
        members.extend(fields);
        let _ = writeln!(self.file, "{}", Json::Object(members).dumps(None));
    }
}

fn lock(stream: &Mutex<Stream>) -> MutexGuard<'_, Stream> {
    stream.lock().unwrap_or_else(|e| e.into_inner())
}

fn heartbeat(stream: &mut Stream, host: &str) {
    stream.emit(
        "heartbeat",
        None,
        vec![
            ("host".into(), Json::Str(host.to_string())),
            ("pid".into(), Json::Int(std::process::id().into())),
        ],
    );
}

pub struct Events {
    stream: Option<Arc<Mutex<Stream>>>,
    /// Dropped to stop the heartbeats.
    beating: Option<Sender<()>>,
    control_dir: String,
    /// Requests that couldn't be moved out of the control directory once
    /// read, so as not to act on them again.
    stuck: std::collections::HashSet<String>,
}

/// The names of the requests waiting in a control directory, in order.
fn requests(control_dir: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(control_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

impl Events {
    /// Events that go nowhere, for before the run directory exists.
    pub fn none() -> Events {
        Events {
            stream: None,
            beating: None,
            control_dir: String::new(),
            stuck: std::collections::HashSet::new(),
        }
    }

    /// Start the stream in `run_dir`. A run directory can be used again (`run
    /// -d DIR/.`), and what an earlier run left there isn't this run's: its
    /// events, after which this run would seem to have ended already, and
    /// requests nobody took, which would cancel this run as it starts.
    pub fn open(run_dir: &str) -> Events {
        let dir = py::join(run_dir, ".ugc");
        let control_dir = py::join(&dir, "control");
        let done = py::join(&control_dir, "done");
        let _ = fs::create_dir_all(&done);
        for name in requests(&control_dir) {
            let _ = fs::rename(
                py::join(&control_dir, &name),
                py::join(&done, &format!("stale-{name}")),
            );
        }
        let stream = py::join(&dir, "events.jsonl");
        let _ = File::create(&stream);
        let file = File::options().create(true).append(true).open(&stream).ok();
        Events {
            stream: file.map(|file| Arc::new(Mutex::new(Stream { file, seq: 0 }))),
            beating: None,
            control_dir,
            stuck: std::collections::HashSet::new(),
        }
    }

    /// Append an event.
    pub fn emit(&mut self, kind: &str, call: Option<&str>, fields: Vec<(String, Json)>) {
        if let Some(stream) = &self.stream {
            lock(stream).emit(kind, call, fields);
        }
    }

    /// Say that the run is going, now and every few seconds until
    /// [`Events::stop_heartbeats`]. A thread of its own says so, because the
    /// one writing the other events can be busy for longer than that (linking
    /// the outputs of a task that made a million files, say), and a run that
    /// has gone quiet looks dead to `ugc-wdl cleanup` and `tui`.
    pub fn start_heartbeats(&mut self) {
        self.beat_every(HEARTBEAT);
    }

    fn beat_every(&mut self, every: Duration) {
        let Some(stream) = &self.stream else { return };
        let host = hostname();
        heartbeat(&mut lock(stream), &host);
        let stream = Arc::clone(stream);
        let (tx, rx) = mpsc::channel::<()>();
        let beat = move || {
            while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(every) {
                let mut stream = lock(&stream);
                // (the run may have ended while this waited for the stream)
                if let Err(TryRecvError::Disconnected) = rx.try_recv() {
                    break;
                }
                heartbeat(&mut stream, &host);
            }
        };
        if std::thread::Builder::new()
            .name("heartbeat".into())
            .spawn(beat)
            .is_ok()
        {
            self.beating = Some(tx);
        }
    }

    /// No heartbeat follows this.
    pub fn stop_heartbeats(&mut self) {
        self.beating = None;
        if let Some(stream) = &self.stream {
            // (one being written is in the stream once this has the lock)
            drop(lock(stream));
        }
    }

    /// A call's new state.
    pub fn call(&mut self, call: &str, state: CallState, mut fields: Vec<(String, Json)>) {
        fields.insert(
            0,
            ("state".to_string(), Json::Str(state.name().to_string())),
        );
        self.emit("call", Some(call), fields);
    }

    /// The calls a workflow makes, when it starts: see [`plan`].
    pub fn plan(&mut self, call: &str, wf: &Workflow) {
        self.emit("plan", Some(call), vec![("calls".into(), plan(wf))]);
    }

    /// Take the requests waiting in the control directory, moving each file to
    /// `done/`.
    pub fn poll_control(&mut self) -> Vec<Cancel> {
        let mut out = Vec::new();
        if self.control_dir.is_empty() {
            return out;
        }
        for name in requests(&self.control_dir) {
            if self.stuck.contains(&name) {
                continue;
            }
            let path = py::join(&self.control_dir, &name);
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let done = py::join(&py::join(&self.control_dir, "done"), &name);
            if fs::rename(&path, done).is_err() && fs::remove_file(&path).is_err() {
                self.stuck.insert(name.clone());
            }
            let Ok(Json::Object(members)) = Json::loads(&text) else {
                self.emit(
                    "control",
                    None,
                    vec![
                        ("file".into(), Json::Str(name)),
                        ("error".into(), Json::Str("not a JSON object".into())),
                    ],
                );
                continue;
            };
            let get = |k: &str| members.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
            match get("action") {
                Some(Json::Str(a)) if a == "cancel" => {
                    let call = match get("call") {
                        Some(Json::Str(c)) => Some(c),
                        _ => None,
                    };
                    self.emit(
                        "control",
                        None,
                        vec![
                            ("file".into(), Json::Str(name)),
                            ("action".into(), Json::Str("cancel".into())),
                            ("target".into(), call.clone().map_or(Json::Null, Json::Str)),
                        ],
                    );
                    out.push(Cancel { call });
                }
                _ => self.emit(
                    "control",
                    None,
                    vec![
                        ("file".into(), Json::Str(name)),
                        ("error".into(), Json::Str("unknown action".into())),
                    ],
                ),
            }
        }
        out
    }
}

/// The calls a workflow makes, in the order of its source, so that viewers can
/// show the calls that haven't started yet: each call's name, its callee's,
/// whether that's a workflow, and whether the call is in a scatter or a
/// conditional section.
pub fn plan(wf: &Workflow) -> Json {
    fn walk(nodes: &[WorkflowNode], scatter: bool, conditional: bool, out: &mut Vec<Json>) {
        for node in nodes {
            match node {
                WorkflowNode::Call(c) => out.push(Json::Object(vec![
                    ("name".into(), Json::Str(c.name.clone())),
                    ("callee".into(), Json::Str(c.callee.name().to_string())),
                    (
                        "subworkflow".into(),
                        Json::Bool(matches!(c.callee, Callee::Workflow(_))),
                    ),
                    ("scatter".into(), Json::Bool(scatter)),
                    ("conditional".into(), Json::Bool(conditional)),
                ])),
                WorkflowNode::Scatter(s) => walk(&s.body, true, conditional, out),
                WorkflowNode::Conditional(c) => walk(&c.body, scatter, true, out),
                WorkflowNode::Decl(_) => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(&wf.body, false, false, &mut out);
    Json::Array(out)
}

/// This host's name.
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_and_control_requests() {
        let dir =
            std::env::temp_dir().join(format!("ugc-events-{}", super::super::fs::unique_suffix()));
        let dir = dir.to_str().unwrap().to_string();
        fs::create_dir_all(&dir).unwrap();
        let mut ev = Events::open(&dir);
        ev.call("call-a", CallState::Running, vec![]);
        fs::write(
            py::join(&dir, ".ugc/control/1.json"),
            r#"{"action":"cancel","call":"call-a"}"#,
        )
        .unwrap();
        fs::write(
            py::join(&dir, ".ugc/control/2.json"),
            r#"{"action":"cancel"}"#,
        )
        .unwrap();
        assert_eq!(
            ev.poll_control(),
            vec![
                Cancel {
                    call: Some("call-a".into())
                },
                Cancel { call: None }
            ]
        );
        assert!(ev.poll_control().is_empty());
        let text = fs::read_to_string(py::join(&dir, ".ugc/events.jsonl")).unwrap();
        let first = text.lines().next().unwrap();
        assert!(first.starts_with(r#"{"seq": 1, "time": "#), "{first}");
        assert!(
            first.ends_with(r#""kind": "call", "call": "call-a", "state": "RUNNING"}"#),
            "{first}"
        );
        assert_eq!(text.lines().count(), 3);

        // The directory used again: a request nobody took isn't for the new
        // run, and the stream starts over.
        fs::write(
            py::join(&dir, ".ugc/control/3.json"),
            r#"{"action":"cancel"}"#,
        )
        .unwrap();
        let mut ev = Events::open(&dir);
        assert!(ev.poll_control().is_empty());
        assert!(fs::metadata(py::join(&dir, ".ugc/control/done/stale-3.json")).is_ok());
        ev.call("call-b", CallState::Running, vec![]);
        let text = fs::read_to_string(py::join(&dir, ".ugc/events.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.starts_with(r#"{"seq": 1, "#), "{text}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn heartbeats_of_their_own() {
        let dir =
            std::env::temp_dir().join(format!("ugc-beats-{}", super::super::fs::unique_suffix()));
        let dir = dir.to_str().unwrap().to_string();
        fs::create_dir_all(&dir).unwrap();
        let mut ev = Events::open(&dir);
        ev.beat_every(Duration::from_millis(10));
        // (as when the thread writing the other events is busy)
        std::thread::sleep(Duration::from_millis(200));
        ev.stop_heartbeats();
        ev.emit("run_finished", None, vec![]);
        std::thread::sleep(Duration::from_millis(50));
        let text = fs::read_to_string(py::join(&dir, ".ugc/events.jsonl")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let (last, beats) = lines.split_last().unwrap();
        assert!(beats.len() >= 3, "{text}");
        for (i, line) in beats.iter().enumerate() {
            assert!(
                line.starts_with(&format!(r#"{{"seq": {}, "#, i + 1)),
                "{text}"
            );
            assert!(line.contains(r#""kind": "heartbeat", "host": "#), "{text}");
        }
        assert!(last.contains(r#""kind": "run_finished""#), "{text}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
