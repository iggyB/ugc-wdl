//! A run as the viewer sees it: built by following the run's event stream
//! (`.ugc/events.jsonl`), or for a run directory without one (miniwdl's, or
//! ugc-wdl's from before the stream existed), from the directory's layout.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

/// A call's state, as the viewer shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    /// In the workflow, but not started: its inputs aren't ready.
    Waiting,
    /// Ready, waiting for a task slot.
    Queued,
    /// Waiting for its image or resources, or in a cluster's queue.
    Pending,
    Running,
    Retrying,
    Done,
    Cached,
    Failed,
    Cancelled,
    /// Seen in a run directory without an event stream, with neither outputs
    /// nor an error.
    Unknown,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Waiting => "WAITING",
            State::Queued => "QUEUED",
            State::Pending => "PENDING",
            State::Running => "RUNNING",
            State::Retrying => "RETRYING",
            State::Done => "DONE",
            State::Cached => "CACHED",
            State::Failed => "FAILED",
            State::Cancelled => "CANCELLED",
            State::Unknown => "UNKNOWN",
        }
    }

    fn parse(s: &str) -> Option<State> {
        Some(match s {
            "QUEUED" => State::Queued,
            "PENDING" => State::Pending,
            "RUNNING" => State::Running,
            "RETRYING" => State::Retrying,
            "DONE" => State::Done,
            "CACHED" => State::Cached,
            "FAILED" => State::Failed,
            "CANCELLED" => State::Cancelled,
            _ => return None,
        })
    }

    /// Whether the call is over.
    pub fn ended(self) -> bool {
        matches!(
            self,
            State::Done | State::Cached | State::Failed | State::Cancelled
        )
    }

    /// Whether the call has started and not ended (so it can be cancelled).
    pub fn active(self) -> bool {
        matches!(
            self,
            State::Queued | State::Pending | State::Running | State::Retrying
        )
    }
}

/// How a cluster job ended (from `sacct`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JobEnd {
    pub state: String,
    pub exit_code: String,
    pub reason: String,
}

/// What an attempt used, as its backend measured it.
#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub cpu_seconds: Option<f64>,
    pub wall_seconds: Option<f64>,
    pub peak_memory_bytes: Option<i64>,
    pub memory_requested: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Call {
    /// Its run directory, relative to the run's (`.` for a task run on its
    /// own).
    pub id: String,
    /// The call (or run, `.`) it belongs to.
    pub parent: String,
    /// Its name in the workflow (`download` for a download).
    pub name: String,
    pub callee: String,
    pub subworkflow: bool,
    /// For a download, what it downloads.
    pub uri: Option<String>,
    /// The WDL file the task is in.
    pub source: Option<String>,
    pub state: State,
    pub attempt: i64,
    pub job: Option<String>,
    pub cluster: Option<String>,
    /// The job's state in the cluster's queue (from `squeue`), while it waits.
    pub slurm_state: Option<String>,
    /// Why the job is waiting, while it waits.
    pub reason: Option<String>,
    pub nodes: Option<String>,
    pub job_end: Option<JobEnd>,
    /// What its latest attempt used (a `usage` event).
    pub usage: Option<Usage>,
    pub error: Option<String>,
    pub message: Option<String>,
    /// When the call appeared, started its latest attempt and ended (seconds
    /// since the epoch).
    pub seen: f64,
    pub pending_since: Option<f64>,
    pub started: Option<f64>,
    pub ended: Option<f64>,
    /// The order it appeared in.
    pub order: usize,
}

impl Call {
    fn new(id: &str, time: f64, order: usize) -> Call {
        Call {
            id: id.to_string(),
            parent: parent_of(id),
            name: name_of(id),
            callee: String::new(),
            subworkflow: false,
            uri: None,
            source: None,
            state: State::Queued,
            attempt: 0,
            job: None,
            cluster: None,
            slurm_state: None,
            reason: None,
            nodes: None,
            job_end: None,
            usage: None,
            error: None,
            message: None,
            seen: time,
            pending_since: None,
            started: None,
            ended: None,
            order,
        }
    }

    /// How long it has been running (or ran), as of `now`.
    pub fn elapsed(&self, now: f64) -> Option<f64> {
        let start = self.started?;
        Some((self.ended.unwrap_or(now) - start).max(0.0))
    }

    /// Why it's waiting or why it failed, in a word or two: Slurm's reason
    /// (`OUT_OF_MEMORY`, `TIMEOUT`...) when it says more than that the job
    /// failed.
    pub fn why(&self) -> String {
        if let Some(end) = &self.job_end
            && self.state == State::Failed
            && !matches!(end.state.as_str(), "" | "COMPLETED" | "FAILED")
        {
            return end.state.clone();
        }
        if matches!(self.state, State::Pending)
            && let Some(r) = &self.reason
            && !r.is_empty()
            && r != "None"
        {
            return format!("({r})");
        }
        if self.state == State::Failed
            && let Some(e) = &self.error
        {
            return e.clone();
        }
        String::new()
    }
}

/// A call the workflow makes, from its plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub name: String,
    pub callee: String,
    pub subworkflow: bool,
    pub scatter: bool,
    pub conditional: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub time: f64,
    pub ok: bool,
    pub error: Option<String>,
    pub message: Option<String>,
}

/// A request the runner picked up from the control directory.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlNote {
    pub time: f64,
    pub file: String,
    pub target: Option<String>,
    pub error: Option<String>,
}

/// An option of the run's configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigOption {
    pub section: String,
    pub key: String,
    pub value: String,
    pub source: String,
    pub replaced: Option<String>,
}

/// What `.ugc/run.json` says about how the run was started.
#[derive(Debug, Clone, Default)]
pub struct RunInfo {
    pub source: String,
    pub task: bool,
    pub cfg_file: Option<String>,
    pub config: Vec<ConfigOption>,
}

impl RunInfo {
    pub fn option(&self, section: &str, key: &str) -> Option<&str> {
        self.config
            .iter()
            .find(|o| o.section == section && o.key == key)
            .map(|o| o.value.as_str())
    }
}

/// Whether the runner is still at work.
#[derive(Debug, Clone, PartialEq)]
pub enum Liveness {
    /// Heartbeats are arriving.
    Live {
        host: String,
    },
    Finished,
    /// No heartbeat for a while.
    NotResponding {
        age: f64,
        host: String,
        pid: i64,
    },
    /// The runner's process is gone (seen from its own host).
    Died {
        host: String,
        pid: i64,
    },
    /// No event stream.
    Unknown,
}

/// How long without a heartbeat (sent every 5 s) before the runner counts as
/// not responding.
const SILENCE: f64 = 15.0;

/// Follows a growing file, a line at a time.
struct Tail {
    path: String,
    offset: u64,
    partial: Vec<u8>,
}

impl Tail {
    /// The complete lines added since the last call, and whether the file was
    /// replaced or truncated (so what was read before no longer holds).
    fn read(&mut self) -> (Vec<String>, bool) {
        let Ok(mut f) = File::open(&self.path) else {
            return (Vec::new(), false);
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let mut reset = false;
        if len < self.offset {
            self.offset = 0;
            self.partial.clear();
            reset = true;
        }
        if len == self.offset || f.seek(SeekFrom::Start(self.offset)).is_err() {
            return (Vec::new(), reset);
        }
        let mut buf = Vec::new();
        let Ok(n) = f.take(len - self.offset).read_to_end(&mut buf) else {
            return (Vec::new(), reset);
        };
        self.offset += n as u64;
        self.partial.extend_from_slice(&buf);
        let mut lines = Vec::new();
        if let Some(end) = self.partial.iter().rposition(|b| *b == b'\n') {
            let rest = self.partial.split_off(end + 1);
            for line in self.partial.split(|b| *b == b'\n') {
                if !line.is_empty() {
                    lines.push(String::from_utf8_lossy(line).into_owned());
                }
            }
            self.partial = rest;
        }
        (lines, reset)
    }
}

pub struct Model {
    /// The run directory.
    pub dir: String,
    pub name: String,
    pub host: String,
    pub pid: i64,
    pub backend: String,
    pub concurrency: i64,
    pub version: String,
    pub start: Option<f64>,
    pub heartbeat: Option<f64>,
    /// The time of the latest event.
    pub latest: Option<f64>,
    pub finished: Option<Finished>,
    pub calls: Vec<Call>,
    index: HashMap<String, usize>,
    /// The calls each workflow makes (`.` for the run's own).
    pub plans: HashMap<String, Vec<Planned>>,
    pub controls: Vec<ControlNote>,
    pub info: Option<RunInfo>,
    /// Built from the directory's layout, without an event stream.
    pub reduced: bool,
    tail: Option<Tail>,
    /// Lines that weren't events.
    pub bad_lines: usize,
}

impl Model {
    /// The run in `dir`, as far as its event stream goes so far.
    pub fn open(dir: &str) -> Model {
        let dir = py::abspath(dir);
        let events = py::join(&dir, ".ugc/events.jsonl");
        let mut model = Model::empty(&dir);
        if Path::new(&events).is_file() {
            model.tail = Some(Tail {
                path: events,
                offset: 0,
                partial: Vec::new(),
            });
            model.refresh();
        } else {
            model.reduced = true;
            model.scan_layout();
        }
        model
    }

    fn empty(dir: &str) -> Model {
        let base = Path::new(dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Model {
            dir: dir.to_string(),
            name: run_name(&base),
            host: String::new(),
            pid: 0,
            backend: String::new(),
            concurrency: 0,
            version: String::new(),
            start: None,
            heartbeat: None,
            latest: None,
            finished: None,
            calls: Vec::new(),
            index: HashMap::new(),
            plans: HashMap::new(),
            controls: Vec::new(),
            info: None,
            reduced: false,
            tail: None,
            bad_lines: 0,
        }
    }

    /// Read what's new; whether anything changed.
    pub fn refresh(&mut self) -> bool {
        if self.reduced {
            let before = self.signature();
            self.calls.clear();
            self.index.clear();
            self.scan_layout();
            return self.signature() != before;
        }
        let Some(tail) = &mut self.tail else {
            return false;
        };
        let (lines, reset) = tail.read();
        if reset {
            let tail = self.tail.take();
            *self = Model::empty(&self.dir);
            self.tail = tail;
        }
        let mut changed = reset;
        for line in lines {
            match Json::loads(&line) {
                Ok(event) => {
                    self.apply(&event);
                    changed = true;
                }
                Err(_) => self.bad_lines += 1,
            }
        }
        if self.info.is_none() {
            self.info = read_run_info(&self.dir);
            changed |= self.info.is_some();
        }
        changed
    }

    fn signature(&self) -> Vec<(String, State)> {
        self.calls.iter().map(|c| (c.id.clone(), c.state)).collect()
    }

    /// Apply one event.
    pub fn apply(&mut self, event: &Json) {
        let time = num(event, "time").unwrap_or(0.0);
        self.latest = Some(self.latest.map_or(time, |t| t.max(time)));
        match str_of(event, "kind").unwrap_or("") {
            "run_start" => {
                self.start = Some(time);
                if let Some(n) = str_of(event, "name") {
                    self.name = n.to_string();
                }
                self.host = str_of(event, "host").unwrap_or("").to_string();
                self.pid = int(event, "pid").unwrap_or(0);
                self.backend = str_of(event, "backend").unwrap_or("").to_string();
                self.concurrency = int(event, "task_concurrency").unwrap_or(0);
                self.version = str_of(event, "version").unwrap_or("").to_string();
                self.heartbeat = Some(time);
            }
            "heartbeat" => {
                self.heartbeat = Some(time);
                if let Some(h) = str_of(event, "host") {
                    self.host = h.to_string();
                }
                if let Some(p) = int(event, "pid") {
                    self.pid = p;
                }
            }
            "run_finished" => {
                let error = str_of(event, "error").map(str::to_string);
                self.finished = Some(Finished {
                    time,
                    ok: error.is_none(),
                    error,
                    message: str_of(event, "message").map(str::to_string),
                });
            }
            "plan" => {
                let call = str_of(event, "call").unwrap_or(".").to_string();
                let calls = match field(event, "calls") {
                    Some(Json::Array(items)) => items
                        .iter()
                        .map(|c| Planned {
                            name: str_of(c, "name").unwrap_or("").to_string(),
                            callee: str_of(c, "callee").unwrap_or("").to_string(),
                            subworkflow: flag(c, "subworkflow"),
                            scatter: flag(c, "scatter"),
                            conditional: flag(c, "conditional"),
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                self.plans.insert(call, calls);
            }
            "control" => self.controls.push(ControlNote {
                time,
                file: str_of(event, "file").unwrap_or("").to_string(),
                target: str_of(event, "target").map(str::to_string),
                error: str_of(event, "error").map(str::to_string),
            }),
            "call" => {
                let Some(id) = str_of(event, "call") else {
                    return;
                };
                let c = self.call_mut(id, time);
                if let Some(n) = str_of(event, "name") {
                    c.name = n.to_string();
                }
                if let Some(n) = str_of(event, "callee") {
                    c.callee = n.to_string();
                }
                if flag(event, "subworkflow") {
                    c.subworkflow = true;
                }
                if let Some(u) = str_of(event, "uri") {
                    c.uri = Some(u.to_string());
                }
                if let Some(s) = str_of(event, "source") {
                    c.source = Some(s.to_string());
                }
                if let Some(a) = int(event, "attempt") {
                    if a != c.attempt {
                        c.usage = None;
                    }
                    c.attempt = a;
                }
                if let Some(j) = str_of(event, "job")
                    && c.job.as_deref() != Some(j)
                {
                    c.job = Some(j.to_string());
                    c.job_end = None;
                    c.nodes = None;
                }
                if let Some(cl) = str_of(event, "cluster") {
                    c.cluster = Some(cl.to_string());
                }
                let Some(state) = str_of(event, "state").and_then(State::parse) else {
                    return;
                };
                match state {
                    State::Pending => {
                        if c.state != State::Pending {
                            c.pending_since = Some(time);
                        }
                        if let Some(s) = str_of(event, "slurm_state") {
                            c.slurm_state = Some(s.to_string());
                        }
                        if let Some(r) = str_of(event, "reason") {
                            c.reason = Some(r.to_string());
                        }
                    }
                    State::Running => {
                        if c.state != State::Running || c.started.is_none() {
                            c.started = Some(time);
                        }
                        c.ended = None;
                        c.reason = None;
                        c.slurm_state = None;
                        if let Some(n) = str_of(event, "nodes") {
                            c.nodes = Some(n.to_string());
                        }
                    }
                    State::Retrying => {
                        c.ended = Some(time);
                    }
                    s if s.ended() => {
                        c.ended = Some(time);
                        if c.started.is_none() && s == State::Done {
                            c.started = Some(c.seen);
                        }
                        if let Some(e) = str_of(event, "error") {
                            c.error = Some(e.to_string());
                        }
                        if let Some(m) = str_of(event, "message") {
                            c.message = Some(m.to_string());
                        }
                    }
                    _ => {}
                }
                // a retry starts over (but keeps the running state the backend
                // reports, which may come first)
                if !(state == State::Pending && c.state == State::Running) {
                    c.state = state;
                }
            }
            "usage" => {
                let Some(id) = str_of(event, "call") else {
                    return;
                };
                let c = self.call_mut(id, time);
                c.usage = Some(Usage {
                    cpu_seconds: num(event, "cpu_seconds"),
                    wall_seconds: num(event, "wall_seconds"),
                    peak_memory_bytes: int(event, "peak_memory_bytes"),
                    memory_requested: int(event, "memory_bytes"),
                });
            }
            "job_end" => {
                let Some(id) = str_of(event, "call") else {
                    return;
                };
                let c = self.call_mut(id, time);
                c.job_end = Some(JobEnd {
                    state: str_of(event, "state").unwrap_or("").to_string(),
                    exit_code: str_of(event, "exit_code").unwrap_or("").to_string(),
                    reason: str_of(event, "reason").unwrap_or("").to_string(),
                });
            }
            _ => {}
        }
    }

    fn call_mut(&mut self, id: &str, time: f64) -> &mut Call {
        let i = match self.index.get(id) {
            Some(&i) => i,
            None => {
                let i = self.calls.len();
                let mut call = Call::new(id, time, i);
                if id == "." {
                    call.name = self.name.clone();
                    call.parent = String::new();
                }
                self.calls.push(call);
                self.index.insert(id.to_string(), i);
                i
            }
        };
        &mut self.calls[i]
    }

    pub fn call(&self, id: &str) -> Option<&Call> {
        self.index.get(id).map(|&i| &self.calls[i])
    }

    /// Whether the run is a task run on its own.
    pub fn is_task_run(&self) -> bool {
        self.index.contains_key(".") || self.info.as_ref().is_some_and(|i| i.task)
    }

    /// The runner's state as of `now`.
    pub fn liveness(&self, now: f64) -> Liveness {
        if self.finished.is_some() {
            return Liveness::Finished;
        }
        let Some(beat) = self.heartbeat else {
            return Liveness::Unknown;
        };
        if !self.host.is_empty() && self.host == local_host() && self.pid > 0 && !alive(self.pid) {
            return Liveness::Died {
                host: self.host.clone(),
                pid: self.pid,
            };
        }
        let age = now - beat;
        if age > SILENCE {
            return Liveness::NotResponding {
                age,
                host: self.host.clone(),
                pid: self.pid,
            };
        }
        Liveness::Live {
            host: self.host.clone(),
        }
    }

    /// The calls of `parent`, grouped by name in the order of its plan (and
    /// then of appearance), each group's members in shard order.
    pub fn groups(&self, parent: &str) -> Vec<Group> {
        self.groups_among(
            parent,
            self.children().get(parent).map_or(&[], Vec::as_slice),
        )
    }

    /// The calls within each call (by their places in `calls`), for looking
    /// up many calls' at once without going through them all for each.
    pub fn children(&self) -> Children<'_> {
        let mut children: Children = HashMap::new();
        for (i, c) in self.calls.iter().enumerate() {
            if c.id != "." {
                children.entry(c.parent.as_str()).or_default().push(i);
            }
        }
        children
    }

    /// [`Self::groups`], given the calls of `parent` (from [`Self::children`]).
    pub fn groups_among(&self, parent: &str, calls: &[usize]) -> Vec<Group> {
        let mut names: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let plan = self.plans.get(parent);
        if let Some(plan) = plan {
            for p in plan {
                if seen.insert(p.name.clone()) {
                    names.push(p.name.clone());
                }
            }
        }
        let mut members: HashMap<String, Vec<usize>> = HashMap::new();
        for &i in calls {
            let c = &self.calls[i];
            if seen.insert(c.name.clone()) {
                names.push(c.name.clone());
            }
            members.entry(c.name.clone()).or_default().push(i);
        }
        names
            .into_iter()
            .map(|name| {
                let mut m = members.remove(&name).unwrap_or_default();
                m.sort_by(|&a, &b| natural_cmp(&self.calls[a].id, &self.calls[b].id));
                let planned = plan.and_then(|p| p.iter().find(|p| p.name == name).cloned());
                Group {
                    name,
                    members: m,
                    planned,
                }
            })
            .collect()
    }

    /// Counts of the run's tasks by state (not counting subworkflow calls,
    /// counting planned calls that haven't started as waiting).
    pub fn counts(&self) -> Counts {
        let mut n = Counts::default();
        for c in &self.calls {
            if c.subworkflow {
                continue;
            }
            n.add(c.state);
        }
        if self.finished.is_none() {
            let children = self.children();
            for parent in self.workflow_ids() {
                let calls = children.get(parent.as_str()).map_or(&[][..], Vec::as_slice);
                for g in self.groups_among(&parent, calls) {
                    if g.members.is_empty() && g.planned.as_ref().is_some_and(|p| !p.subworkflow) {
                        n.add(State::Waiting);
                    }
                }
            }
        }
        n
    }

    /// The run itself and its subworkflow calls.
    fn workflow_ids(&self) -> Vec<String> {
        let mut ids = vec![".".to_string()];
        ids.extend(
            self.calls
                .iter()
                .filter(|c| c.subworkflow && c.state != State::Cached)
                .map(|c| c.id.clone()),
        );
        ids
    }

    /// The calls with a job on a cluster.
    pub fn jobs(&self) -> Vec<usize> {
        let mut out: Vec<usize> = (0..self.calls.len())
            .filter(|&i| self.calls[i].job.is_some())
            .collect();
        out.sort_by(|&a, &b| {
            let (a, b) = (&self.calls[a], &self.calls[b]);
            natural_cmp(
                a.job.as_deref().unwrap_or(""),
                b.job.as_deref().unwrap_or(""),
            )
        });
        out
    }

    /// Build the calls from the directory's layout: each `call-*` directory
    /// (and download) is a call, done if it has `outputs.json` and failed if it
    /// has `error.json`.
    fn scan_layout(&mut self) {
        let top_done = Path::new(&py::join(&self.dir, "outputs.json")).is_file();
        let top_failed = Path::new(&py::join(&self.dir, "error.json")).is_file();
        if top_done || top_failed {
            let time = mtime(&py::join(
                &self.dir,
                if top_done {
                    "outputs.json"
                } else {
                    "error.json"
                },
            ));
            self.finished = Some(Finished {
                time: time.unwrap_or(0.0),
                ok: top_done,
                error: if top_failed {
                    read_error_class(&py::join(&self.dir, "error.json"))
                } else {
                    None
                },
                message: None,
            });
        }
        self.start = mtime(&self.dir).or(self.start);
        if Path::new(&py::join(&self.dir, "task.log")).is_file() {
            // a task run on its own
            let mut c = Call::new(".", self.start.unwrap_or(0.0), 0);
            c.parent = String::new();
            c.name = self.name.clone();
            layout_state(&mut c, &self.dir, self.finished.is_some());
            self.index.insert(".".into(), 0);
            self.calls.push(c);
            self.scan_dir(&self.dir.clone(), "", 0);
            return;
        }
        self.scan_dir(&self.dir.clone(), "", 0);
    }

    fn scan_dir(&mut self, dir: &str, prefix: &str, depth: usize) {
        if depth > 16 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort_by(|a, b| natural_cmp(a, b));
        for name in names {
            let path = py::join(dir, &name);
            if name == "download" {
                let Ok(entries) = fs::read_dir(&path) else {
                    continue;
                };
                let mut subs: Vec<String> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                subs.sort_by(|a, b| natural_cmp(a, b));
                for sub in subs {
                    let id = format!("{prefix}download/{sub}");
                    self.layout_call(&id, &py::join(&path, &sub), false);
                }
                continue;
            }
            if !name.starts_with("call-") {
                continue;
            }
            let id = format!("{prefix}{name}");
            let sub = Path::new(&py::join(&path, "workflow.log")).is_file();
            self.layout_call(&id, &path, sub);
            if sub {
                self.scan_dir(&path, &format!("{id}/"), depth + 1);
            }
        }
    }

    fn layout_call(&mut self, id: &str, path: &str, subworkflow: bool) {
        let order = self.calls.len();
        let mut c = Call::new(id, mtime(path).unwrap_or(0.0), order);
        c.subworkflow = subworkflow;
        layout_state(&mut c, path, self.finished.is_some());
        self.index.insert(id.to_string(), order);
        self.calls.push(c);
    }
}

fn layout_state(c: &mut Call, path: &str, run_over: bool) {
    let outputs = py::join(path, "outputs.json");
    let error = py::join(path, "error.json");
    c.started = mtime(path);
    if Path::new(&outputs).is_file() {
        c.state = State::Done;
        c.ended = mtime(&outputs);
    } else if Path::new(&error).is_file() {
        c.ended = mtime(&error);
        let class = read_error_class(&error);
        c.state = if class.as_deref() == Some("Terminated") {
            State::Cancelled
        } else {
            State::Failed
        };
        c.error = class;
    } else if run_over {
        c.state = State::Unknown;
    } else {
        c.state = State::Running;
    }
}

/// The error class in an `error.json`, following its cause to the root as the
/// runner does.
pub fn read_error_class(path: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut j = Json::loads(&text).ok()?;
    loop {
        match field(&j, "cause") {
            Some(cause @ Json::Object(_)) => j = cause.clone(),
            _ => return str_of(&j, "error").map(str::to_string),
        }
    }
}

fn read_run_info(dir: &str) -> Option<RunInfo> {
    let text = fs::read_to_string(py::join(dir, ".ugc/run.json")).ok()?;
    let j = Json::loads(&text).ok()?;
    let config = match field(&j, "config") {
        Some(Json::Array(items)) => items
            .iter()
            .map(|o| ConfigOption {
                section: str_of(o, "section").unwrap_or("").to_string(),
                key: str_of(o, "key").unwrap_or("").to_string(),
                value: str_of(o, "value").unwrap_or("").to_string(),
                source: str_of(o, "source").unwrap_or("").to_string(),
                replaced: str_of(o, "replaced").map(str::to_string),
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(RunInfo {
        source: str_of(&j, "source").unwrap_or("").to_string(),
        task: flag(&j, "task"),
        cfg_file: str_of(&j, "cfg_file").map(str::to_string),
        config,
    })
}

/// The calls of one name in a workflow: one, or a scatter's.
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub members: Vec<usize>,
    pub planned: Option<Planned>,
}

impl Group {
    /// Whether to show it as a scatter, folded into one row.
    pub fn scatter(&self) -> bool {
        self.planned.as_ref().is_some_and(|p| p.scatter) || self.members.len() > 1
    }
}

/// The calls within each call: from a call's ID to their places in the
/// model's `calls`.
pub type Children<'a> = HashMap<&'a str, Vec<usize>>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub waiting: usize,
    pub queued: usize,
    pub pending: usize,
    pub running: usize,
    pub done: usize,
    pub cached: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub unknown: usize,
}

impl Counts {
    pub fn add(&mut self, s: State) {
        match s {
            State::Waiting => self.waiting += 1,
            State::Queued => self.queued += 1,
            State::Pending => self.pending += 1,
            State::Running | State::Retrying => self.running += 1,
            State::Done => self.done += 1,
            State::Cached => self.cached += 1,
            State::Failed => self.failed += 1,
            State::Cancelled => self.cancelled += 1,
            State::Unknown => self.unknown += 1,
        }
    }

    pub fn total(&self) -> usize {
        self.waiting
            + self.queued
            + self.pending
            + self.running
            + self.done
            + self.cached
            + self.failed
            + self.cancelled
            + self.unknown
    }

    pub fn over(&self) -> usize {
        self.done + self.cached + self.failed + self.cancelled
    }
}

/// The call a call's run directory belongs to: its workflow's call, or for a
/// download, the call that waits on it.
pub fn parent_of(id: &str) -> String {
    if id == "." {
        return String::new();
    }
    if let Some(i) = id.rfind("/download/") {
        return id[..i].to_string();
    }
    if id.starts_with("download/") {
        return ".".to_string();
    }
    match id.rfind('/') {
        Some(i) => id[..i].to_string(),
        None => ".".to_string(),
    }
}

/// A call's name from its run directory: `call-NAME`, with a scatter's indices
/// after another `-` (WDL names have no `-`).
pub fn name_of(id: &str) -> String {
    let last = id.rsplit('/').next().unwrap_or(id);
    if id.starts_with("download/") || id.contains("/download/") {
        return "download".to_string();
    }
    let rest = last.strip_prefix("call-").unwrap_or(last);
    rest.split('-').next().unwrap_or(rest).to_string()
}

/// A run's name from its directory's name, `YYYYMMDD_HHMMSS_NAME`.
pub fn run_name(base: &str) -> String {
    let b = base.as_bytes();
    if b.len() > 16
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'_'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'_'
    {
        return base[16..].to_string();
    }
    base.to_string()
}

/// Compare strings with their runs of digits as numbers, so that shard 2 comes
/// before shard 10.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (da, db) = (&a[..na], &b[..nb]);
                let ta = trim_zeros(da);
                let tb = trim_zeros(db);
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(y);
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let n = d.iter().take_while(|c| **c == b'0').count();
    if n == d.len() {
        &d[d.len().saturating_sub(1)..]
    } else {
        &d[n..]
    }
}

pub fn field<'a>(j: &'a Json, key: &str) -> Option<&'a Json> {
    match j {
        Json::Object(members) => members.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

pub fn str_of<'a>(j: &'a Json, key: &str) -> Option<&'a str> {
    match field(j, key) {
        Some(Json::Str(s)) => Some(s),
        _ => None,
    }
}

fn num(j: &Json, key: &str) -> Option<f64> {
    match field(j, key) {
        Some(Json::Float(x)) => Some(*x),
        Some(Json::Int(i)) => Some(*i as f64),
        _ => None,
    }
}

fn int(j: &Json, key: &str) -> Option<i64> {
    match field(j, key) {
        Some(Json::Int(i)) => Some(*i),
        _ => None,
    }
}

fn flag(j: &Json, key: &str) -> bool {
    matches!(field(j, key), Some(Json::Bool(true)))
}

/// A file's modification time, in seconds since the epoch.
pub fn mtime(path: &str) -> Option<f64> {
    let m = fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Seconds since the epoch.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

pub fn local_host() -> String {
    ugc_wdl_core::runtime::events::hostname()
}

/// Whether a process exists.
fn alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn ev(text: &str) -> Json {
        Json::loads(text).unwrap()
    }

    /// A model built from events, without a file.
    pub(crate) fn model_of(events: &[&str]) -> Model {
        let mut m = Model::empty("/runs/20260930_142311_germline");
        for e in events {
            m.apply(&ev(e));
        }
        m
    }

    pub(crate) const GERMLINE: &[&str] = &[
        r#"{"seq": 1, "time": 100.0, "kind": "run_start", "name": "germline", "dir": "/runs/20260930_142311_germline", "host": "login02", "pid": 4412, "version": "0.1.0", "backend": "slurm_singularity", "task_concurrency": 200}"#,
        r#"{"seq": 2, "time": 100.0, "kind": "heartbeat", "host": "login02", "pid": 4412}"#,
        r#"{"seq": 3, "time": 100.0, "kind": "plan", "call": ".", "calls": [{"name": "Preprocess", "callee": "Preprocess", "subworkflow": false, "scatter": false, "conditional": false}, {"name": "HaplotypeCaller", "callee": "HaplotypeCaller", "subworkflow": false, "scatter": true, "conditional": false}, {"name": "GatherVcfs", "callee": "GatherVcfs", "subworkflow": false, "scatter": false, "conditional": false}]}"#,
        r#"{"seq": 4, "time": 100.1, "kind": "call", "call": "call-Preprocess", "state": "QUEUED", "name": "Preprocess", "callee": "Preprocess", "source": "/w/germline.wdl"}"#,
        r#"{"seq": 5, "time": 100.2, "kind": "call", "call": "call-Preprocess", "state": "PENDING", "attempt": 1}"#,
        r#"{"seq": 6, "time": 101.0, "kind": "call", "call": "call-Preprocess", "state": "PENDING", "attempt": 1, "job": "812201", "slurm_state": "PENDING", "reason": "Priority"}"#,
        r#"{"seq": 7, "time": 103.0, "kind": "call", "call": "call-Preprocess", "state": "RUNNING", "attempt": 1, "job": "812201", "nodes": "cn021"}"#,
        r#"{"seq": 8, "time": 110.0, "kind": "call", "call": "call-Preprocess", "state": "DONE"}"#,
        r#"{"seq": 9, "time": 110.1, "kind": "call", "call": "call-HaplotypeCaller-10", "state": "QUEUED", "name": "HaplotypeCaller", "callee": "HaplotypeCaller"}"#,
        r#"{"seq": 10, "time": 110.1, "kind": "call", "call": "call-HaplotypeCaller-2", "state": "QUEUED", "name": "HaplotypeCaller", "callee": "HaplotypeCaller"}"#,
        r#"{"seq": 11, "time": 110.1, "kind": "call", "call": "call-HaplotypeCaller-0", "state": "QUEUED", "name": "HaplotypeCaller", "callee": "HaplotypeCaller"}"#,
        r#"{"seq": 12, "time": 111.0, "kind": "call", "call": "call-HaplotypeCaller-0", "state": "RUNNING", "attempt": 1, "job": "812240", "nodes": "cn033"}"#,
        r#"{"seq": 13, "time": 111.0, "kind": "call", "call": "call-HaplotypeCaller-2", "state": "PENDING", "attempt": 1, "job": "812241", "slurm_state": "PENDING", "reason": "Resources"}"#,
        r#"{"seq": 14, "time": 111.0, "kind": "call", "call": "call-HaplotypeCaller-10", "state": "RUNNING", "attempt": 1, "job": "812242", "nodes": "cn012"}"#,
        r#"{"seq": 15, "time": 120.0, "kind": "job_end", "call": "call-HaplotypeCaller-10", "attempt": 1, "job": "812242", "state": "OUT_OF_MEMORY", "exit_code": "0:125"}"#,
        r#"{"seq": 16, "time": 120.0, "kind": "call", "call": "call-HaplotypeCaller-10", "state": "FAILED", "error": "CommandFailed", "message": "task command failed with exit status 137"}"#,
        r#"{"seq": 17, "time": 121.0, "kind": "heartbeat", "host": "login02", "pid": 4412}"#,
    ];

    #[test]
    fn calls_follow_their_events() {
        let m = model_of(GERMLINE);
        assert_eq!(m.name, "germline");
        assert_eq!(m.backend, "slurm_singularity");
        let pre = m.call("call-Preprocess").unwrap();
        assert_eq!(pre.state, State::Done);
        assert_eq!(pre.job.as_deref(), Some("812201"));
        assert_eq!(pre.nodes.as_deref(), Some("cn021"));
        assert_eq!(pre.elapsed(500.0), Some(7.0));
        assert_eq!(pre.source.as_deref(), Some("/w/germline.wdl"));
        let pending = m.call("call-HaplotypeCaller-2").unwrap();
        assert_eq!(pending.state, State::Pending);
        assert_eq!(pending.why(), "(Resources)");
        let failed = m.call("call-HaplotypeCaller-10").unwrap();
        assert_eq!(failed.state, State::Failed);
        assert_eq!(failed.why(), "OUT_OF_MEMORY");
        assert_eq!(failed.error.as_deref(), Some("CommandFailed"));
    }

    /// The calls of every call at once say what asking for each one's says.
    #[test]
    fn children_of_every_call() {
        let m = model_of(GERMLINE);
        let children = m.children();
        assert!(!children.contains_key("call-Preprocess"));
        let mut parents: Vec<&str> = m.calls.iter().map(|c| c.parent.as_str()).collect();
        parents.push(".");
        for parent in parents {
            let calls = children.get(parent).map_or(&[][..], Vec::as_slice);
            let one_by_one: Vec<usize> = (0..m.calls.len())
                .filter(|&i| m.calls[i].parent == parent && m.calls[i].id != ".")
                .collect();
            assert_eq!(calls, one_by_one, "{parent}");
            let names = |gs: Vec<Group>| -> Vec<(String, Vec<usize>)> {
                gs.into_iter().map(|g| (g.name, g.members)).collect()
            };
            assert_eq!(
                names(m.groups(parent)),
                names(m.groups_among(parent, calls))
            );
        }
    }

    #[test]
    fn groups_follow_the_plan_and_shard_order() {
        let m = model_of(GERMLINE);
        let groups = m.groups(".");
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["Preprocess", "HaplotypeCaller", "GatherVcfs"]);
        assert!(groups[1].scatter());
        assert!(!groups[0].scatter());
        let shards: Vec<&str> = groups[1]
            .members
            .iter()
            .map(|&i| m.calls[i].id.as_str())
            .collect();
        assert_eq!(
            shards,
            [
                "call-HaplotypeCaller-0",
                "call-HaplotypeCaller-2",
                "call-HaplotypeCaller-10"
            ]
        );
        assert!(groups[2].members.is_empty());
        let n = m.counts();
        assert_eq!(
            (n.done, n.running, n.pending, n.failed, n.waiting),
            (1, 1, 1, 1, 1)
        );
        assert_eq!((n.total(), n.over()), (5, 2));
    }

    #[test]
    fn liveness_from_heartbeats() {
        let mut m = model_of(GERMLINE);
        // (on another host, so its pid isn't checked)
        assert_eq!(
            m.liveness(125.0),
            Liveness::Live {
                host: "login02".into()
            }
        );
        assert!(matches!(
            m.liveness(140.0),
            Liveness::NotResponding { pid: 4412, .. }
        ));
        m.apply(&ev(
            r#"{"seq": 18, "time": 130.0, "kind": "run_finished", "outcome": "failed", "error": "CommandFailed", "message": "x"}"#,
        ));
        assert_eq!(m.liveness(1000.0), Liveness::Finished);
        assert!(!m.finished.as_ref().unwrap().ok);
    }

    #[test]
    fn a_dead_runner_on_this_host() {
        let mut m = model_of(&GERMLINE[..2]);
        m.host = local_host();
        m.pid = i32::MAX as i64;
        assert!(matches!(m.liveness(101.0), Liveness::Died { .. }));
        m.pid = std::process::id() as i64;
        assert!(matches!(m.liveness(101.0), Liveness::Live { .. }));
    }

    /// A call that waits for another run's claim on its call cache key says
    /// so, until it's taken up again.
    #[test]
    fn waiting_for_another_run() {
        let mut m = model_of(&[
            r#"{"seq": 1, "time": 1.0, "kind": "run_start", "name": "w", "host": "h", "pid": 1}"#,
            r#"{"seq": 2, "time": 1.1, "kind": "call", "call": "call-t", "state": "QUEUED", "name": "t", "callee": "t"}"#,
            r#"{"seq": 3, "time": 1.2, "kind": "call", "call": "call-t", "state": "PENDING", "reason": "another run is computing it"}"#,
        ]);
        let t = m.call("call-t").unwrap();
        assert_eq!(t.state, State::Pending);
        assert_eq!(t.why(), "(another run is computing it)");
        assert_eq!(t.pending_since, Some(1.2));
        m.apply(&ev(
            r#"{"seq": 4, "time": 9.0, "kind": "call", "call": "call-t", "state": "PENDING", "reason": ""}"#,
        ));
        let t = m.call("call-t").unwrap();
        assert_eq!((t.state, t.why()), (State::Pending, String::new()));
        assert_eq!(t.pending_since, Some(1.2));
    }

    #[test]
    fn retries_and_subworkflows() {
        let m = model_of(&[
            r#"{"seq": 1, "time": 1.0, "kind": "run_start", "name": "w", "host": "h", "pid": 1}"#,
            r#"{"seq": 2, "time": 1.0, "kind": "call", "call": "call-sub", "state": "RUNNING", "name": "sub", "callee": "inner", "subworkflow": true}"#,
            r#"{"seq": 3, "time": 1.0, "kind": "plan", "call": "call-sub", "calls": [{"name": "t", "callee": "t", "subworkflow": false, "scatter": false, "conditional": false}, {"name": "u", "callee": "u", "subworkflow": false, "scatter": false, "conditional": true}]}"#,
            r#"{"seq": 4, "time": 1.1, "kind": "call", "call": "call-sub/call-t", "state": "QUEUED", "name": "t", "callee": "t"}"#,
            r#"{"seq": 5, "time": 1.2, "kind": "call", "call": "call-sub/call-t", "state": "RUNNING", "attempt": 1}"#,
            r#"{"seq": 6, "time": 2.0, "kind": "call", "call": "call-sub/call-t", "state": "RETRYING", "attempt": 1}"#,
            r#"{"seq": 7, "time": 2.5, "kind": "call", "call": "call-sub/call-t", "state": "RUNNING", "attempt": 2}"#,
            r#"{"seq": 8, "time": 2.5, "kind": "call", "call": "call-sub/download/0", "state": "QUEUED", "name": "download", "callee": "aria2c", "uri": "https://x/y"}"#,
        ]);
        let t = m.call("call-sub/call-t").unwrap();
        assert_eq!(
            (t.state, t.attempt, t.started),
            (State::Running, 2, Some(2.5))
        );
        assert_eq!(t.parent, "call-sub");
        let d = m.call("call-sub/download/0").unwrap();
        assert_eq!(
            (d.parent.as_str(), d.name.as_str()),
            ("call-sub", "download")
        );
        let groups = m.groups("call-sub");
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["t", "u", "download"]);
        // the subworkflow call isn't a task; its waiting call counts
        let n = m.counts();
        assert_eq!((n.running, n.queued, n.waiting, n.total()), (1, 1, 1, 3));
    }

    #[test]
    fn names_and_parents_from_run_directories() {
        assert_eq!(name_of("call-square-0-12-1-2"), "square");
        assert_eq!(name_of("call-greet-0-a/call-say"), "say");
        assert_eq!(name_of("download/3"), "download");
        assert_eq!(parent_of("call-greet-0-a/call-say"), "call-greet-0-a");
        assert_eq!(parent_of("call-x"), ".");
        assert_eq!(parent_of("download/0"), ".");
        assert_eq!(parent_of("call-x/download/1"), "call-x");
        assert_eq!(run_name("20260930_142311_germline"), "germline");
        assert_eq!(run_name("mine"), "mine");
        assert_eq!(natural_cmp("call-a-2", "call-a-10"), Ordering::Less);
        assert_eq!(
            natural_cmp("call-a-0-12-1-2", "call-a-0-12-0-1"),
            Ordering::Greater
        );
        assert_eq!(natural_cmp("x007", "x7"), Ordering::Equal);
    }

    #[test]
    fn following_a_file() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-model-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let dir = dir.to_str().unwrap().to_string();
        fs::create_dir_all(py::join(&dir, ".ugc")).unwrap();
        let events = py::join(&dir, ".ugc/events.jsonl");
        let mut text = String::new();
        for e in &GERMLINE[..4] {
            text.push_str(e);
            text.push('\n');
        }
        // half a line, as if the runner were writing it
        text.push_str(&GERMLINE[4][..20]);
        fs::write(&events, &text).unwrap();
        let mut m = Model::open(&dir);
        assert_eq!(m.calls.len(), 1);
        assert_eq!(m.calls[0].state, State::Queued);
        let mut more = GERMLINE[4][20..].to_string();
        more.push('\n');
        fs::OpenOptions::new()
            .append(true)
            .open(&events)
            .unwrap()
            .write_all(more.as_bytes())
            .unwrap();
        assert!(m.refresh());
        assert_eq!(m.calls[0].state, State::Pending);
        assert!(!m.refresh());
        assert_eq!(m.bad_lines, 0);
        // replaced by a shorter file: start over
        fs::write(&events, format!("{}\n", GERMLINE[0])).unwrap();
        assert!(m.refresh());
        assert!(m.calls.is_empty());
        assert_eq!(m.name, "germline");
        fs::remove_dir_all(&dir).unwrap();
    }

    use std::io::Write;

    #[test]
    fn miniwdl_run_directories() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-layout-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let top = dir.join("20260101_000000_w");
        let d = |p: &str| {
            let p = top.join(p);
            fs::create_dir_all(&p).unwrap();
            p
        };
        fs::write(d("").join("workflow.log"), "").unwrap();
        fs::write(d("call-a").join("outputs.json"), "{}").unwrap();
        fs::write(
            d("call-b-0").join("error.json"),
            r#"{"error": "CommandFailed", "message": "x"}"#,
        )
        .unwrap();
        d("call-b-1");
        let sub = d("call-s");
        fs::write(sub.join("workflow.log"), "").unwrap();
        fs::write(d("call-s/call-t").join("outputs.json"), "{}").unwrap();
        d("download/0");
        let m = Model::open(top.to_str().unwrap());
        assert!(m.reduced);
        assert_eq!(m.name, "w");
        let state = |id: &str| m.call(id).map(|c| c.state);
        assert_eq!(state("call-a"), Some(State::Done));
        assert_eq!(state("call-b-0"), Some(State::Failed));
        assert_eq!(
            m.call("call-b-0").unwrap().error.as_deref(),
            Some("CommandFailed")
        );
        assert_eq!(state("call-b-1"), Some(State::Running));
        assert!(m.call("call-s").unwrap().subworkflow);
        assert_eq!(state("call-s/call-t"), Some(State::Done));
        assert_eq!(state("download/0"), Some(State::Running));
        assert_eq!(m.liveness(0.0), Liveness::Unknown);
        fs::write(
            top.join("error.json"),
            r#"{"error": "RunFailed", "cause": {"error": "CommandFailed"}}"#,
        )
        .unwrap();
        let m = Model::open(top.to_str().unwrap());
        assert_eq!(m.call("call-b-1").unwrap().state, State::Unknown);
        assert_eq!(
            m.finished.as_ref().unwrap().error.as_deref(),
            Some("CommandFailed")
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
