//! The driver: runs a task or workflow to the end on one thread (miniwdl's
//! thread pools and `_workflow_main_loop`). It steps the workflows' state
//! machines, queues their task calls for `[scheduler] task_concurrency` slots
//! and the host's CPUs and memory, has the backend run each attempt, and
//! passes results back up. Worker threads only run commands and do the tasks'
//! long file work ([`super::filework`]), and report back through a channel.
//! Along the way it writes the event stream, follows the control directory,
//! and handles termination signals and `fail_fast`.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;
use ugc_wdl_lang::typed::{Call, Callee, Task, Workflow};

use super::backend::{Backend, DockerfileBuild, Handle, Isolation, Launch, Report, Reporter};
use super::cache::{CallCache, call_cache_key};
use super::claim::{Claimed, Claims};
use super::container::HostLimits;
use super::download::{self, TempFile, add_downloadable_defaults};
use super::error::{Class, RunError};
use super::events::{CallState, Events, hostname};
use super::filework::{self, Chores, Stop};
use super::fs::{LocalTime, exists, pathsize};
use super::log::Logger;
use super::settings::Settings;
use super::signals;
use super::task::{AttemptEnd, Next, Source, TaskRun};
use super::values::{parse_byte_size, rewrite_env_paths};
use super::workflow::{CallInstructions, Sources, WorkflowRun};
use crate::msg;

/// What to run.
pub enum Target<'w> {
    Task(&'w Rc<Task>),
    Workflow(&'w Workflow),
}

/// How a run ended.
pub struct Outcome {
    /// The top-level run directory, once made.
    pub run_dir: Option<String>,
    pub result: Result<Env, RunError>,
}

/// The workflow and job a call was made for.
#[derive(Debug, Clone)]
struct Parent {
    wf: usize,
    job: String,
    /// The call's cache key, for the paths relative to WDL sources it used.
    cache_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for a task slot.
    Queued,
    /// Waiting for another run, which has claimed its call cache key, to
    /// store the result or give up (`[call_cache] claim`).
    Claim,
    /// Waiting for its input URIs to download.
    Downloading,
    /// Waiting for the task hook's answer (`[task_runtime] hook`).
    Hook,
    /// Waiting for its inputs to be copied into its working directory
    /// (`[file_io] copy_input_files`).
    Copying,
    /// Waiting for its image.
    Image,
    /// Waiting for CPUs and memory.
    Resources,
    /// Holding its CPUs and memory, waiting for its image to be built from its
    /// `runtime.inlineDockerfile` (which miniwdl builds when the task runs).
    Building,
    Running,
    /// Waiting for its chores between two steps (see `Then`).
    Tidying,
    Finished,
}

/// What a task goes on with once its chores are done (`filework::Chores`).
enum Then {
    /// Its command ended, so: decide what follows the attempt.
    Ended(AttemptEnd),
    /// Its command succeeded and its outputs are linked, so: write them down.
    Finish(Env),
    /// Its attempt failed and what it left is deleted, so: the next attempt.
    Retry,
    /// It failed and what it left is deleted, so: it has ended, with this
    /// error.
    Failed(RunError),
}

struct TaskSlot {
    parent: Option<Parent>,
    task: Rc<Task>,
    source: Source,
    inputs: Env,
    run_id: String,
    parent_dir: Option<String>,
    top: bool,
    /// The call's run directory relative to the top one, for events.
    call: String,
    run: Option<TaskRun>,
    phase: Phase,
    has_slot: bool,
    image: Option<String>,
    /// Its `runtime.inlineDockerfile`, to build its image from once it has its
    /// CPUs and memory.
    build: Option<DockerfileBuild>,
    reserved: (i64, i64),
    handle: Option<Handle>,
    /// Stops the copying of its inputs.
    copying: Option<Stop>,
    /// What follows its chores.
    then: Option<Then>,
    /// Cancelled from the control directory.
    cancelled: bool,
    since: Instant,
    attempt: u32,
    /// Whether its running attempt was killed for running out of memory.
    out_of_memory: bool,
    /// Whether its running attempt's job was ended for running out of time.
    timed_out: bool,
    /// Whether the attempt being retried ran out of memory, and of time (for
    /// the task hook).
    ran_out: (bool, bool),
    /// Whether the hook is being asked about a retry (whose working directory
    /// is made after it has answered) rather than about the first attempt.
    retrying: bool,
    /// Its call cache key, once looked up.
    cache_key: String,
    /// Whether its outputs came from the call cache.
    cached: bool,
    /// Whether this run holds the claim on its call cache key.
    claimed: bool,
    /// The logger its logger descends from, if not its workflow's.
    prefix: Option<Logger>,
    /// For a download of an input URI, what's being downloaded and for whom.
    fetch: Option<Fetch>,
    /// Its own input URIs being downloaded, before it can start.
    downloads: Option<TaskDownloads>,
}

impl TaskSlot {
    fn new(
        task: Rc<Task>,
        source: Source,
        inputs: Env,
        run_id: String,
        parent_dir: Option<String>,
        call: String,
    ) -> TaskSlot {
        TaskSlot {
            parent: None,
            task,
            source,
            inputs,
            run_id,
            parent_dir,
            top: false,
            call,
            run: None,
            phase: Phase::Queued,
            has_slot: false,
            image: None,
            build: None,
            reserved: (0, 0),
            handle: None,
            copying: None,
            then: None,
            cancelled: false,
            since: Instant::now(),
            attempt: 0,
            out_of_memory: false,
            timed_out: false,
            ran_out: (false, false),
            retrying: false,
            cache_key: String::new(),
            cached: false,
            claimed: false,
            prefix: None,
            fetch: None,
            downloads: None,
        }
    }
}

/// A download of an input URI, which runs one of miniwdl's downloader tasks
/// (miniwdl's `download.run_cached`).
struct Fetch {
    uri: String,
    directory: bool,
    waiter: Waiter,
    /// The logger of the workflow or task it's for.
    logger: Logger,
    /// The download cache entry it's to become, when it runs in the cache's
    /// `ops` directory.
    cache_path: Option<String>,
    /// Whether that entry was there already (but not used).
    preexists: bool,
    /// AWS credentials for the downloader, deleted when it's done.
    _credentials: Option<TempFile>,
    /// Whether it's been looked for in the run's downloads and the download
    /// cache and readied to run.
    begun: bool,
}

/// Whom a download is for.
#[derive(Debug, Clone, Copy)]
enum Waiter {
    Workflow(usize),
    Task(usize),
}

/// A workflow's downloads of the URIs among its inputs, before it starts
/// (miniwdl's `_download_workflow_input_files`): each on a task slot, up to
/// `[scheduler] download_concurrency` at once.
struct WfDownloads {
    /// The URIs not scheduled yet.
    pending: VecDeque<(String, bool)>,
    scheduled: usize,
    outstanding: usize,
    cached: usize,
    bytes: u64,
}

/// A task's downloads of the URIs among its inputs, one after another
/// (miniwdl's `_download_task_input_files`).
struct TaskDownloads {
    /// The inputs, with the defaults that are URIs.
    inputs: Env,
    /// The URIs among them, in order (repeats included).
    uris: Vec<(String, bool)>,
    next: usize,
    local: HashMap<(String, bool), String>,
    downloaded: usize,
    bytes: u64,
    cached: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Active,
    Done,
    Failed,
}

/// The subworkflow calls of one nesting depth: as many run at once as
/// `[scheduler] subworkflow_concurrency` allows, and the rest wait their turn
/// (miniwdl's thread pool for each depth).
#[derive(Default)]
struct Depth<'w> {
    running: usize,
    waiting: VecDeque<Waiting<'w>>,
}

/// A subworkflow call that waits for others of its depth to end.
struct Waiting<'w> {
    /// The workflow making the call.
    wf: usize,
    ci: CallInstructions<'w>,
}

struct WfSlot<'w> {
    parent: Option<Parent>,
    /// How many workflows deep this one's call is (0 for the top one).
    depth: usize,
    run: WorkflowRun<'w>,
    call: String,
    status: Status,
    dirty: bool,
    cache_key: String,
    inputs: Env,
    /// Its input URIs being downloaded, before it can start.
    downloads: Option<WfDownloads>,
}

pub struct Driver<'w> {
    settings: Rc<Settings>,
    root: Logger,
    sources: &'w Sources,
    backend: Box<dyn Backend>,
    limits: HostLimits,
    concurrency: usize,
    /// How many subworkflow calls of one depth run at once.
    subworkflow_concurrency: usize,
    tasks: Vec<TaskSlot>,
    wfs: Vec<WfSlot<'w>>,
    /// The subworkflow calls of each depth, from 1.
    depths: Vec<Depth<'w>>,
    queue: VecDeque<usize>,
    waiting_resources: Vec<usize>,
    /// Downloads to start again at a moment (see `run_dir_taken`).
    deferred: Vec<(Instant, usize)>,
    slots_used: usize,
    used_cpu: i64,
    used_mem: i64,
    tx: Sender<Report>,
    rx: Receiver<Report>,
    cache: Rc<CallCache>,
    claims: Claims,
    /// Whether the top-level task or workflow's outputs came from the cache.
    top_cached: bool,
    events: Events,
    top_dir: Option<String>,
    top_logger: Option<Logger>,
    result: Option<Result<Env, RunError>>,
    terminating: bool,
    aborted: bool,
    last_control: Instant,
    /// Called with the top-level run directory once it exists.
    on_started: Option<StartedHook<'w>>,
}

type StartedHook<'w> = Box<dyn FnMut(&str) + 'w>;

/// What a call that waits for another run's claim on its call cache key is
/// `PENDING` for, in the event stream.
const CLAIM_REASON: &str = "another run is computing it";
const TICK: Duration = Duration::from_millis(250);
const CONTROL_POLL: Duration = Duration::from_secs(1);
const RUN_DIR_RETRY: Duration = Duration::from_millis(500);
/// How long a task's or a workflow's expressions may take to evaluate before
/// the log says so (see [`note_slow`]).
const SLOW_EVALUATION: Duration = Duration::from_secs(1);

/// Say so when evaluating expressions took long. They're evaluated by the
/// driver itself, which starts no task and takes no task's end meanwhile: a
/// `read_json()` of a large file or a `glob()` of a large directory holds up
/// the scheduling for as long as it takes. The line is there to tell from
/// real runs whether that ever matters.
fn note_slow(logger: &Logger, of: &str, took: Duration) {
    if took >= SLOW_EVALUATION {
        logger.notice(msg!(
            "slow evaluation held up the scheduler",
            of = of,
            seconds = (took.as_secs_f64() * 10.0).round() / 10.0
        ));
    }
}

impl<'w> Driver<'w> {
    /// `root` is the logger the run's loggers descend from (`wdl`).
    pub fn new(
        settings: Rc<Settings>,
        root: Logger,
        sources: &'w Sources,
        backend: Box<dyn Backend>,
        cache: CallCache,
    ) -> Driver<'w> {
        let (tx, rx) = mpsc::channel();
        let limits = backend.host_limits();
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let concurrency = if settings.task_concurrency > 0 {
            settings.task_concurrency as usize
        } else {
            cpus
        };
        let subworkflow_concurrency = if settings.subworkflow_concurrency > 0 {
            settings.subworkflow_concurrency as usize
        } else {
            concurrency.max(cpus)
        };
        let claims = Claims::new(
            &settings,
            format!("{} pid {}", hostname(), std::process::id()),
        );
        Driver {
            settings,
            cache: Rc::new(cache),
            claims,
            top_cached: false,
            root,
            sources,
            backend,
            limits,
            concurrency,
            subworkflow_concurrency,
            tasks: Vec::new(),
            wfs: Vec::new(),
            depths: Vec::new(),
            queue: VecDeque::new(),
            waiting_resources: Vec::new(),
            deferred: Vec::new(),
            slots_used: 0,
            used_cpu: 0,
            used_mem: 0,
            tx,
            rx,
            events: Events::none(),
            top_dir: None,
            top_logger: None,
            result: None,
            terminating: false,
            aborted: false,
            last_control: Instant::now(),
            on_started: None,
        }
    }

    /// Have `f` called with the top-level run directory once it exists (and its
    /// event stream has started).
    pub fn on_started(&mut self, f: impl FnMut(&str) + 'w) {
        self.on_started = Some(Box::new(f));
    }

    /// Run `target` with `inputs` under `run_dir` (the current directory by
    /// default; used as is when it ends in `/.`).
    pub fn run(mut self, target: Target<'w>, inputs: &Env, run_dir: Option<&str>) -> Outcome {
        signals::install();
        super::fs::raise_open_files();
        match target {
            Target::Task(task) => {
                let source = self.sources.task(task);
                let mut slot = TaskSlot::new(
                    task.clone(),
                    source,
                    inputs.clone(),
                    task.name.clone(),
                    run_dir.map(str::to_string),
                    ".".into(),
                );
                slot.top = true;
                self.tasks.push(slot);
                self.queue.push_back(0);
            }
            Target::Workflow(wf) => {
                let source = self.sources.workflow(wf);
                let mut run = match WorkflowRun::create(
                    self.settings.clone(),
                    &self.root,
                    wf,
                    source,
                    inputs,
                    &wf.name,
                    run_dir,
                    true,
                    self.cache.clone(),
                ) {
                    Ok(run) => run,
                    Err(e) => {
                        return Outcome {
                            run_dir: None,
                            result: Err(e),
                        };
                    }
                };
                self.started(&run.run_dir.clone(), &run.logger.clone(), &wf.name);
                self.events.plan(".", wf);
                match self.look_up(&wf.name, wf.digest(), inputs, &wf.interface.outputs) {
                    Err(e) => self.result = Some(Err(run.fail(e))),
                    Ok((_, Some(cached))) => {
                        self.top_cached = true;
                        self.result = Some(match run.finish_cached(&cached) {
                            Ok(()) => Ok(cached),
                            Err(e) => Err(run.fail(e)),
                        });
                    }
                    Ok((cache_key, None)) => {
                        run.log_version();
                        run.logger.info(msg!(
                            "task thread pool initialized",
                            task_concurrency = self.concurrency as i64
                        ));
                        self.wfs.push(WfSlot {
                            parent: None,
                            depth: 0,
                            run,
                            call: ".".into(),
                            status: Status::Active,
                            dirty: true,
                            cache_key,
                            inputs: inputs.clone(),
                            downloads: None,
                        });
                        self.download_wf_inputs(0);
                    }
                }
            }
        }
        self.main_loop();
        let result = self.result.take().expect("finished");
        let mut fields = vec![(
            "state".to_string(),
            Json::Str(
                match (&result, self.aborted) {
                    (Ok(_), _) => "DONE",
                    (Err(_), true) => "CANCELLED",
                    (Err(_), false) => "FAILED",
                }
                .into(),
            ),
        )];
        if let Err(e) = &result {
            let root = e.root_cause();
            fields.push(("error".into(), Json::Str(root.class_name().into())));
            fields.push(("message".into(), Json::Str(root.message.clone())));
        }
        if self.top_cached {
            fields.push(("cached".into(), Json::Bool(true)));
        }
        self.events.stop_heartbeats();
        self.events.emit("run_finished", None, fields);
        Outcome {
            run_dir: self.top_dir.clone(),
            result,
        }
    }

    /// The call cache key for a call of a task or workflow, and the outputs the
    /// cache has for it.
    fn look_up(
        &self,
        name: &str,
        digest: &str,
        inputs: &Env,
        output_types: &[(String, ugc_wdl_lang::types::Type)],
    ) -> Result<(String, Option<Env>), RunError> {
        let key = call_cache_key(name, digest, inputs)?;
        let cached = self.cache.get(&key, inputs, output_types);
        Ok((key, cached))
    }

    /// The top-level run directory exists: start the event stream.
    fn started(&mut self, run_dir: &str, logger: &Logger, name: &str) {
        self.top_dir = Some(run_dir.to_string());
        self.top_logger = Some(logger.clone());
        self.events = Events::open(run_dir);
        self.events.emit(
            "run_start",
            None,
            vec![
                ("name".into(), Json::Str(name.to_string())),
                ("dir".into(), Json::Str(run_dir.to_string())),
                ("host".into(), Json::Str(hostname())),
                ("pid".into(), Json::Int(std::process::id().into())),
                (
                    "version".into(),
                    Json::Str(env!("CARGO_PKG_VERSION").into()),
                ),
                (
                    "backend".into(),
                    Json::Str(self.settings.backend.name().into()),
                ),
                (
                    "task_concurrency".into(),
                    Json::Int(self.concurrency as i64),
                ),
            ],
        );
        self.events.start_heartbeats();
        if let Some(f) = &mut self.on_started {
            f(run_dir);
        }
    }

    fn main_loop(&mut self) {
        loop {
            self.step_workflows();
            self.fill_subworkflows();
            self.fill_slots();
            let unfinished = self.tasks.iter().any(|t| t.phase != Phase::Finished);
            if self.result.is_some() && !unfinished {
                break;
            }
            if !unfinished
                && !self
                    .wfs
                    .iter()
                    .any(|w| w.dirty && w.status == Status::Active)
            {
                // nothing is running and nothing can start
                let e = RunError::new(
                    super::error::Class::Other("AssertionError"),
                    "deadlocked: no calls are running and none can start",
                );
                match self.wfs.iter().position(|w| w.status == Status::Active) {
                    Some(i) => self.fail_workflow(i, e),
                    None => self.result = Some(Err(e)),
                }
                continue;
            }
            // don't wait when there's more to do already (calls that finished
            // at once, such as cache hits)
            let busy = self
                .wfs
                .iter()
                .any(|w| w.dirty && w.status == Status::Active)
                || (!self.queue.is_empty() && self.slots_used < self.concurrency);
            let timeout = if busy { Duration::ZERO } else { TICK };
            match self.rx.recv_timeout(timeout) {
                Ok(r) => {
                    self.handle(r);
                    while let Ok(r) = self.rx.try_recv() {
                        self.handle(r);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("the driver holds a sender"),
            }
            self.tick();
        }
    }

    fn tick(&mut self) {
        if let Some(sig) = signals::received()
            && !self.terminating
        {
            self.abort(Some(sig), None);
        }
        if !self.deferred.is_empty() {
            self.retry_deferred();
        }
        for t in &mut self.tasks {
            if t.phase == Phase::Running
                && let Some(run) = &mut t.run
            {
                run.poll_stderr();
            }
        }
        if self.last_control.elapsed() >= CONTROL_POLL {
            self.last_control = Instant::now();
            for req in self.events.poll_control() {
                match req.call {
                    None => {
                        if !self.terminating {
                            self.abort(None, Some("cancel request"));
                        }
                    }
                    Some(call) => self.cancel_call(&call),
                }
            }
        }
    }

    fn handle(&mut self, r: Report) {
        match r {
            Report::Log {
                key,
                child,
                level,
                msg,
            } => {
                let mut logger = self.tasks[key]
                    .run
                    .as_ref()
                    .map_or_else(|| self.root.clone(), |r| r.logger.clone());
                if let Some(child) = child {
                    logger = logger.child(child);
                }
                logger.log(level, msg);
            }
            Report::Image { key, result } => match (self.tasks[key].phase, result) {
                (Phase::Image, Ok(tag)) => {
                    self.tasks[key].image = Some(tag);
                    self.request_resources(key);
                }
                (Phase::Building, Ok(tag)) => {
                    self.tasks[key].image = Some(tag);
                    self.start(key);
                }
                (Phase::Image, Err(e)) => self.attempt_ended(key, AttemptEnd::Failed(e)),
                (Phase::Building, Err(e)) => {
                    self.release(key);
                    self.attempt_ended(key, AttemptEnd::Failed(e));
                    self.admit();
                }
                _ => {}
            },
            Report::Queued { key, fields } => self.call_state(key, CallState::Pending, fields),
            Report::Running { key, fields } => self.call_state(key, CallState::Running, fields),
            Report::Usage { key, usage } => {
                if self.tasks[key].phase == Phase::Running {
                    self.tasks[key].out_of_memory |= usage.out_of_memory;
                    self.tasks[key].timed_out |= usage.timed_out;
                }
                let t = &self.tasks[key];
                if t.phase == Phase::Running {
                    let mut all = vec![("attempt".into(), Json::Int(t.attempt.into()))];
                    all.extend(usage.fields());
                    // and what it asked for
                    if let Some(run) = &t.run {
                        let rt = &run.container.borrow().runtime;
                        if let Some(cpu) = rt.cpu {
                            all.push(("cpu".into(), Json::Int(cpu)));
                        }
                        if let Some(m) = rt.memory_reservation.or(rt.memory_limit) {
                            all.push(("memory_bytes".into(), Json::Int(m)));
                        }
                    }
                    let call = t.call.clone();
                    self.events.emit("usage", Some(&call), all);
                }
            }
            Report::JobEnded { key, fields } => {
                let t = &self.tasks[key];
                if t.phase == Phase::Running {
                    let mut all = vec![("attempt".into(), Json::Int(t.attempt.into()))];
                    all.extend(fields);
                    let call = t.call.clone();
                    self.events.emit("job_end", Some(&call), all);
                }
            }
            Report::Exited { key, end } => {
                let t = &mut self.tasks[key];
                if t.phase != Phase::Running {
                    return;
                }
                t.handle = None;
                // the lines written since the last poll (as miniwdl polls once
                // more when the command ends)
                if let Some(run) = &mut t.run {
                    run.poll_stderr();
                }
                self.release(key);
                self.attempt_ended(key, end);
                self.admit();
            }
            Report::Claim { key, failed } => self.claim_settled(key, failed),
            Report::Hooked { key, result } => {
                if self.tasks[key].phase != Phase::Hook {
                    return;
                }
                if self.terminating || self.tasks[key].cancelled {
                    let quiet = !self.tasks[key].cancelled;
                    self.task_failed(key, RunError::terminated(quiet));
                    return;
                }
                let retrying = std::mem::take(&mut self.tasks[key].retrying);
                let run = self.tasks[key].run.as_mut().expect("run");
                match result.and_then(|printed| run.hooked(&printed)) {
                    Ok(()) if retrying => self.new_attempt(key),
                    Ok(()) => self.next_attempt(key),
                    Err(e) => self.task_failed(key, e),
                }
            }
            Report::Copied { key, result } => {
                if self.tasks[key].phase != Phase::Copying {
                    return;
                }
                self.tasks[key].copying = None;
                if self.terminating || self.tasks[key].cancelled {
                    let quiet = !self.tasks[key].cancelled;
                    self.task_failed(key, RunError::terminated(quiet));
                    return;
                }
                match result {
                    Ok(()) => {
                        self.tasks[key].run.as_mut().expect("run").inputs_copied();
                        self.ready_attempt(key);
                    }
                    Err(e) => self.task_failed(key, e),
                }
            }
            Report::Tidied { key, result } => {
                let slot = &mut self.tasks[key];
                if slot.phase != Phase::Tidying {
                    return;
                }
                let run = slot.run.as_mut().expect("run");
                match slot.then.take().expect("what follows") {
                    Then::Ended(end) => self.attempt_decided(key, end),
                    Then::Finish(outputs) => {
                        let finished = result.and_then(|()| {
                            run.finish(outputs, &self.cache, &slot.cache_key, &slot.inputs)
                        });
                        match finished {
                            Ok(outputs) => self.task_ended(key, Ok(outputs)),
                            Err(e) => self.task_failed(key, e),
                        }
                    }
                    Then::Retry => self.retry_attempt(key),
                    Then::Failed(e) => {
                        run.failed();
                        self.task_ended(key, Err(e));
                    }
                }
            }
        }
    }

    /// Note the new state of a task's running attempt.
    fn call_state(&mut self, key: usize, state: CallState, fields: Vec<(String, Json)>) {
        let t = &self.tasks[key];
        if t.phase == Phase::Running {
            let mut all = vec![("attempt".into(), Json::Int(t.attempt.into()))];
            all.extend(fields);
            let call = t.call.clone();
            self.events.call(&call, state, all);
        }
    }

    // ---- workflows ----

    fn step_workflows(&mut self) {
        let mut i = 0;
        while i < self.wfs.len() {
            if self.wfs[i].dirty && self.wfs[i].status == Status::Active {
                self.wfs[i].dirty = false;
                if self.terminating {
                    self.fail_workflow(i, RunError::terminated(false));
                } else {
                    self.step_workflow(i);
                }
            }
            i += 1;
        }
    }

    fn step_workflow(&mut self, i: usize) {
        if self.wfs[i].downloads.is_some() {
            return;
        }
        loop {
            let started = Instant::now();
            let next = self.wfs[i].run.state.step();
            note_slow(
                &self.wfs[i].run.logger,
                "workflow expressions",
                started.elapsed(),
            );
            match next {
                Ok(Some(ci)) => {
                    self.make_call(i, ci);
                    if self.wfs[i].status != Status::Active {
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    self.fail_workflow(i, e);
                    return;
                }
            }
        }
        if self.wfs[i].run.state.outputs().is_some() {
            let slot = &mut self.wfs[i];
            match slot.run.finish(&self.cache, &slot.cache_key, &slot.inputs) {
                Ok(outputs) => {
                    self.wfs[i].status = Status::Done;
                    let call = self.wfs[i].call.clone();
                    if call != "." {
                        self.events.call(&call, CallState::Done, vec![]);
                    }
                    let parent = self.wfs[i].parent.clone();
                    self.deliver(parent, Ok(outputs));
                    if self.wfs[i].depth > 0 {
                        self.subworkflow_ended(self.wfs[i].depth);
                    }
                }
                Err(e) => self.fail_workflow(i, e),
            }
        }
    }

    fn make_call(&mut self, i: usize, ci: CallInstructions<'w>) {
        let wf_dir = self.wfs[i].run.run_dir.clone();
        let call_dir = py::join(&wf_dir, &ci.id);
        if exists(&call_dir) {
            self.wfs[i].run.logger.warning(msg!(
                "call subdirectory already exists, conflict likely",
                dir = call_dir
            ));
        }
        let parent_dir = py::join(&call_dir, ".");
        let call_path = self.call_path(i, &ci.id);
        let callee = ci.call.callee.name().to_string();
        let parent = Parent {
            wf: i,
            job: ci.id.clone(),
            cache_key: call_cache_key(&callee, ci.call.callee.digest(), &ci.inputs)
                .unwrap_or_default(),
        };
        match &ci.call.callee {
            Callee::Task(task) => {
                let key = self.tasks.len();
                let source = self.sources.task(task);
                let mut fields = call_fields(ci.call, false);
                fields.push(("source".into(), Json::Str(source.abspath.clone())));
                let mut slot = TaskSlot::new(
                    task.clone(),
                    source,
                    ci.inputs.clone(),
                    ci.id.clone(),
                    Some(parent_dir),
                    call_path.clone(),
                );
                slot.parent = Some(parent);
                self.tasks.push(slot);
                self.queue.push_back(key);
                self.events.call(&call_path, CallState::Queued, fields);
            }
            Callee::Workflow(_) => {
                let depth = self.wfs[i].depth + 1;
                if self.depths.len() < depth {
                    self.depths.resize_with(depth, Depth::default);
                    let logger = self.top_logger.clone().unwrap_or_else(|| self.root.clone());
                    logger.info(msg!(
                        "subworkflow thread pool initialized",
                        subworkflow_concurrency = self.subworkflow_concurrency as i64,
                        call_depth = (depth - 1) as i64
                    ));
                }
                if self.depths[depth - 1].running < self.subworkflow_concurrency {
                    self.start_subworkflow(i, ci);
                } else {
                    let fields = call_fields(ci.call, true);
                    self.events.call(&call_path, CallState::Queued, fields);
                    self.depths[depth - 1]
                        .waiting
                        .push_back(Waiting { wf: i, ci });
                }
            }
        }
    }

    /// Start a subworkflow call of workflow `i`, which has its turn.
    fn start_subworkflow(&mut self, i: usize, ci: CallInstructions<'w>) {
        let Callee::Workflow(wf) = &ci.call.callee else {
            unreachable!("a subworkflow call");
        };
        let wf: &'w Workflow = wf;
        let depth = self.wfs[i].depth + 1;
        let call_dir = py::join(&self.wfs[i].run.run_dir, &ci.id);
        let parent_dir = py::join(&call_dir, ".");
        let call_path = self.call_path(i, &ci.id);
        let parent = Parent {
            wf: i,
            job: ci.id.clone(),
            cache_key: call_cache_key(&wf.name, wf.digest(), &ci.inputs).unwrap_or_default(),
        };
        let logger = self.wfs[i].run.logger.clone();
        let run = match WorkflowRun::create(
            self.settings.clone(),
            &logger,
            wf,
            self.sources.workflow(wf),
            &ci.inputs,
            &ci.id,
            Some(&parent_dir),
            false,
            self.cache.clone(),
        ) {
            Ok(run) => run,
            Err(e) => {
                self.fail_workflow(i, e);
                return;
            }
        };
        let looked_up = self.look_up(&wf.name, wf.digest(), &ci.inputs, &wf.interface.outputs);
        let j = self.wfs.len();
        self.wfs.push(WfSlot {
            parent: Some(parent.clone()),
            depth,
            run,
            call: call_path.clone(),
            status: Status::Active,
            dirty: true,
            cache_key: String::new(),
            inputs: ci.inputs.clone(),
            downloads: None,
        });
        self.depths[depth - 1].running += 1;
        match looked_up {
            Err(e) => self.fail_workflow(j, e),
            Ok((_, Some(cached))) => match self.wfs[j].run.finish_cached(&cached) {
                Ok(()) => {
                    self.wfs[j].status = Status::Done;
                    let fields = call_fields(ci.call, true);
                    self.events.call(&call_path, CallState::Cached, fields);
                    self.deliver(Some(parent), Ok(cached));
                    self.subworkflow_ended(depth);
                }
                Err(e) => self.fail_workflow(j, e),
            },
            Ok((cache_key, None)) => {
                self.wfs[j].cache_key = cache_key;
                let fields = call_fields(ci.call, true);
                self.events.call(&call_path, CallState::Running, fields);
                self.events.plan(&call_path, wf);
                self.download_wf_inputs(j);
            }
        }
    }

    /// A subworkflow call of `depth` ended, leaving its turn to the next one
    /// waiting (see `fill_subworkflows`).
    fn subworkflow_ended(&mut self, depth: usize) {
        self.depths[depth - 1].running -= 1;
    }

    /// Start the subworkflow calls whose turn has come.
    fn fill_subworkflows(&mut self) {
        for d in 0..self.depths.len() {
            // (nothing starts once the run is stopping; see `fill_slots`)
            while self.terminating || self.depths[d].running < self.subworkflow_concurrency {
                let Some(next) = self.depths[d].waiting.pop_front() else {
                    break;
                };
                if self.terminating {
                    self.drop_subworkflow(next, Some(true));
                } else if self.wfs[next.wf].status == Status::Active {
                    self.start_subworkflow(next.wf, next.ci);
                }
            }
        }
    }

    /// The run directory, relative to the top one, of call `id` of workflow
    /// `i`, for events.
    fn call_path(&self, i: usize, id: &str) -> String {
        match self.wfs[i].call.as_str() {
            "." => id.to_string(),
            p => format!("{p}/{id}"),
        }
    }

    /// A subworkflow call that waited for its turn doesn't get one. Its
    /// workflow hears of that as of a call that was terminated (`quiet` as in
    /// [`RunError::terminated`]), unless it has failed itself.
    fn drop_subworkflow(&mut self, waiting: Waiting<'w>, quiet: Option<bool>) {
        let call_path = self.call_path(waiting.wf, &waiting.ci.id);
        self.events.call(&call_path, CallState::Cancelled, vec![]);
        if let Some(quiet) = quiet {
            let parent = Parent {
                wf: waiting.wf,
                job: waiting.ci.id.clone(),
                cache_key: String::new(),
            };
            self.deliver(Some(parent), Err(RunError::terminated(quiet)));
        }
    }

    /// Pass a call's result to the workflow that made it, or for the top-level
    /// run, record it.
    fn deliver(&mut self, parent: Option<Parent>, result: Result<Env, RunError>) {
        let Some(p) = parent else {
            let failed = result.is_err();
            if self.result.is_none() {
                self.result = Some(result);
            }
            // a failed top-level workflow stops whatever else is running (not
            // so a task run on its own)
            if failed && self.settings.fail_fast && !self.terminating && !self.wfs.is_empty() {
                self.abort(None, None);
            }
            return;
        };
        if self.wfs[p.wf].status != Status::Active {
            return;
        }
        match result {
            Ok(outputs) => {
                // the paths relative to WDL sources the call used affect the
                // workflow's cache entry too
                let add_paths = self.cache.get_add_paths(&p.cache_key);
                let state = &mut self.wfs[p.wf].run.state;
                state.add_paths.borrow_mut().update(&add_paths);
                state.call_finished(&p.job, &outputs);
                self.wfs[p.wf].dirty = true;
            }
            Err(e) => self.fail_workflow(p.wf, e),
        }
    }

    fn fail_workflow(&mut self, i: usize, e: RunError) {
        if self.wfs[i].status != Status::Active {
            return;
        }
        self.wfs[i].status = Status::Failed;
        let wrapper = self.wfs[i].run.fail(e);
        let call = self.wfs[i].call.clone();
        if call != "." {
            let fields = error_fields(&wrapper);
            self.events.call(&call, CallState::Failed, fields);
        }
        // its calls that haven't started are cancelled
        let dropped: Vec<usize> = self
            .queue
            .iter()
            .copied()
            .filter(|&t| self.tasks[t].parent.as_ref().is_some_and(|p| p.wf == i))
            .collect();
        self.queue.retain(|t| !dropped.contains(t));
        for t in dropped {
            self.tasks[t].phase = Phase::Finished;
            let call = self.tasks[t].call.clone();
            self.events.call(&call, CallState::Cancelled, vec![]);
        }
        // and so are its subworkflow calls still waiting for their turn
        let depth = self.wfs[i].depth;
        if let Some(d) = self.depths.get_mut(depth) {
            let (dropped, kept): (VecDeque<Waiting>, VecDeque<Waiting>) =
                std::mem::take(&mut d.waiting)
                    .into_iter()
                    .partition(|w| w.wf == i);
            d.waiting = kept;
            for w in dropped {
                self.drop_subworkflow(w, None);
            }
        }
        let parent = self.wfs[i].parent.clone();
        self.deliver(parent, Err(wrapper));
        if depth > 0 {
            self.subworkflow_ended(depth);
        }
    }

    // ---- tasks ----

    fn fill_slots(&mut self) {
        if self.terminating {
            // Nothing starts once the run is stopping. Whatever is queued all
            // the same must end, or the run would wait for it for ever.
            while let Some(t) = self.queue.pop_front() {
                self.task_ended(t, Err(RunError::terminated(true)));
            }
            return;
        }
        while self.slots_used < self.concurrency && !self.terminating {
            let Some(t) = self.queue.pop_front() else {
                break;
            };
            self.slots_used += 1;
            self.tasks[t].has_slot = true;
            self.start_task(t);
        }
    }

    fn logger_prefix(&self, t: usize) -> Logger {
        if let Some(prefix) = &self.tasks[t].prefix {
            return prefix.clone();
        }
        match &self.tasks[t].parent {
            Some(p) => self.wfs[p.wf].run.logger.clone(),
            None => self.root.clone(),
        }
    }

    fn start_task(&mut self, t: usize) {
        if let Some(f) = &self.tasks[t].fetch {
            if !f.begun {
                self.tasks[t].fetch.as_mut().expect("a download").begun = true;
                if !self.begin_fetch(t) {
                    return;
                }
            }
            if self.run_dir_taken(t) {
                // try again in a moment, without holding up the rest
                self.deferred.push((Instant::now() + RUN_DIR_RETRY, t));
                return;
            }
        }
        let prefix = self.logger_prefix(t);
        let slot = &self.tasks[t];
        // (a download is a run of its own, with a _LAST link)
        let created = TaskRun::create(
            self.settings.clone(),
            &prefix,
            slot.task.clone(),
            slot.source.clone(),
            &slot.inputs,
            &slot.run_id,
            slot.parent_dir.as_deref(),
            slot.top || slot.fetch.is_some(),
        );
        let run = match created {
            Ok(run) => run,
            Err(e) => {
                self.task_ended(t, Err(e));
                return;
            }
        };
        let mut run = run;
        let top = self.tasks[t].top;
        if top {
            run.lock_until_exit();
            let (dir, logger, name) = (
                run.run_dir.clone(),
                run.logger.clone(),
                run.task.name.clone(),
            );
            self.started(&dir, &logger, &name);
        }
        self.tasks[t].run = Some(run);
        let inputs = self.tasks[t].inputs.clone();
        let task = self.tasks[t].task.clone();
        match self.look_up(&task.name, task.digest(), &inputs, &task.interface.outputs) {
            Err(e) => {
                self.task_failed(t, e);
                return;
            }
            Ok((_, Some(cached))) => {
                let finished = self.tasks[t]
                    .run
                    .as_mut()
                    .expect("run")
                    .finish_cached(&self.cache, &cached);
                match finished {
                    Ok(()) => {
                        self.tasks[t].cached = true;
                        self.top_cached |= top;
                        self.task_ended(t, Ok(cached));
                    }
                    Err(e) => self.task_failed(t, e),
                }
                return;
            }
            Ok((cache_key, None)) => self.tasks[t].cache_key = cache_key,
        }
        if self.claim(t, true) {
            self.begin_task(t);
        }
    }

    /// With `[call_cache] claim`: claim the task's call cache key, so that
    /// another run that comes to the same call waits for this one's result.
    /// False if another run holds the claim and the task is to `wait` for
    /// it: it does ([`Phase::Claim`]), and [`Driver::claim_settled`] takes it
    /// up again.
    fn claim(&mut self, t: usize, wait: bool) -> bool {
        if !self.claims.enabled() || self.tasks[t].fetch.is_some() {
            return true;
        }
        let key = self.tasks[t].cache_key.clone();
        let logger = self.tasks[t].run.as_ref().expect("run").logger.clone();
        match self.claims.claim(&key) {
            Ok(Claimed::Held) => {
                self.tasks[t].claimed = true;
                true
            }
            // (one of those who waited with it is quicker: both run it)
            Ok(Claimed::Other(_)) if !wait => true,
            Ok(Claimed::Other(holder)) => {
                logger.notice(msg!(
                    "call cache: waiting for the run that is computing this call",
                    holder = holder
                ));
                self.tasks[t].phase = Phase::Claim;
                // (a task slot is its own by now: it waits as one does for
                // CPUs or a job to start, and says for what)
                let call = self.tasks[t].call.clone();
                let reason = Json::Str(CLAIM_REASON.to_string());
                self.events
                    .call(&call, CallState::Pending, vec![("reason".into(), reason)]);
                let reporter = Reporter {
                    key: t,
                    tx: self.tx.clone(),
                };
                self.claims.wait(&key, reporter);
                false
            }
            Err(e) => {
                // (a cache directory that can't be written to: the task runs
                // as it would without claims)
                logger.warning(msg!(
                    "call cache: no claim, the task runs without one",
                    message = e.to_string()
                ));
                true
            }
        }
    }

    /// The run that had claimed a task's call cache key stored its result,
    /// was stopped or died: take the result, or claim the key and run the
    /// task. If its task `failed`, the task runs here whether or not another
    /// run that waited has the claim by now: a call that fails is tried by
    /// all who waited at once, not by one after another.
    fn claim_settled(&mut self, t: usize, failed: bool) {
        if self.tasks[t].phase != Phase::Claim {
            return;
        }
        if self.terminating || self.tasks[t].cancelled {
            let quiet = !self.tasks[t].cancelled;
            self.task_failed(t, RunError::terminated(quiet));
            return;
        }
        let inputs = self.tasks[t].inputs.clone();
        let task = self.tasks[t].task.clone();
        let top = self.tasks[t].top;
        match self.look_up(&task.name, task.digest(), &inputs, &task.interface.outputs) {
            Err(e) => self.task_failed(t, e),
            Ok((_, Some(cached))) => {
                let finished = self.tasks[t]
                    .run
                    .as_mut()
                    .expect("run")
                    .finish_cached(&self.cache, &cached);
                match finished {
                    Ok(()) => {
                        self.tasks[t].cached = true;
                        self.top_cached |= top;
                        self.task_ended(t, Ok(cached));
                    }
                    Err(e) => self.task_failed(t, e),
                }
            }
            Ok((_, None)) => {
                self.tasks[t].phase = Phase::Queued;
                if failed {
                    let run = self.tasks[t].run.as_ref().expect("run");
                    run.logger.notice(
                        "call cache: the task of the run that was computing this call failed; it runs here",
                    );
                }
                if self.claim(t, !failed) {
                    // (no longer waiting for another run)
                    let call = self.tasks[t].call.clone();
                    let reason = Json::Str(String::new());
                    self.events
                        .call(&call, CallState::Pending, vec![("reason".into(), reason)]);
                    self.begin_task(t);
                }
            }
        }
    }

    /// A task that isn't in the call cache starts: its input URIs first.
    fn begin_task(&mut self, t: usize) {
        let inputs = self.tasks[t].inputs.clone();
        let task = self.tasks[t].task.clone();
        // download the input URIs, if any
        let inputs = add_downloadable_defaults(&task.interface.available_inputs, &inputs);
        let uris = download::uris(&inputs);
        if uris.is_empty() {
            self.prepare_task(t, inputs);
            return;
        }
        self.tasks[t].phase = Phase::Downloading;
        self.tasks[t].downloads = Some(TaskDownloads {
            inputs,
            uris,
            next: 0,
            local: HashMap::new(),
            downloaded: 0,
            bytes: 0,
            cached: 0,
        });
        self.next_task_download(t);
    }

    /// Evaluate a task's inputs (with local copies of the URIs among them),
    /// `runtime {}` and command, and start its first attempt.
    fn prepare_task(&mut self, t: usize, inputs: Env) {
        let initialized = self
            .backend
            .init(&self.tasks[t].run.as_ref().expect("run").logger);
        if let Err(e) = initialized {
            self.task_failed(t, e);
            return;
        }
        let started = Instant::now();
        let run = self.tasks[t].run.as_mut().expect("run");
        let prepared = run.prepare(&inputs, self.limits);
        note_slow(&run.logger, "task inputs and command", started.elapsed());
        if let Err(e) = prepared {
            self.task_failed(t, e);
            return;
        }
        // the hook, if there is one, has its say on the runtime values
        // before the first attempt
        let slot = &self.tasks[t];
        let request = slot.run.as_ref().expect("run").hook_request(
            &slot.call,
            self.limits,
            1,
            (false, false),
        );
        self.ask_hook(t, request);
    }

    /// Run the task hook with `request`, if there is one, before the task's
    /// next attempt.
    fn ask_hook(&mut self, t: usize, request: Option<(Vec<String>, String)>) {
        match request {
            None => self.next_attempt(t),
            Some((argv, request)) => {
                if self.tasks[t].phase == Phase::Queued {
                    self.set_pending(t);
                }
                self.tasks[t].phase = Phase::Hook;
                let reporter = Reporter {
                    key: t,
                    tx: self.tx.clone(),
                };
                super::hook::run(argv, request, reporter);
            }
        }
    }

    /// A failed attempt of task `t` is to be tried again: a new working
    /// directory, then the hook's say (`[task_runtime] hook_retries`), then
    /// the attempt.
    fn retry_attempt(&mut self, t: usize) {
        let slot = &self.tasks[t];
        let request = slot.run.as_ref().expect("run").hook_request(
            &slot.call,
            self.limits,
            slot.attempt + 1,
            slot.ran_out,
        );
        // (the new working directory is made once the hook has had its say:
        // it may say that there is to be no retry)
        if request.is_some() {
            self.tasks[t].retrying = true;
            self.ask_hook(t, request);
        } else {
            self.new_attempt(t);
        }
    }

    /// Make ready for another attempt of task `t`, in a new working
    /// directory, and start it.
    fn new_attempt(&mut self, t: usize) {
        match self.tasks[t].run.as_mut().expect("run").retry() {
            Ok(()) => self.next_attempt(t),
            Err(e) => self.task_failed(t, e),
        }
    }

    // ---- downloads ----

    /// Add a download of `uri` to run as a task, and return its key.
    #[allow(clippy::too_many_arguments)]
    fn add_fetch(
        &mut self,
        uri: &str,
        directory: bool,
        waiter: Waiter,
        logger: Logger,
        prefix: Logger,
        parent_dir: String,
        call: String,
    ) -> usize {
        let task = download::task_for(uri, directory);
        let name = task.name.clone();
        let run_id = format!("download-{name}");
        let mut slot = TaskSlot::new(
            task,
            download::source(),
            Env::new(),
            run_id,
            Some(parent_dir),
            call.clone(),
        );
        slot.prefix = Some(prefix);
        slot.fetch = Some(Fetch {
            uri: uri.to_string(),
            directory,
            waiter,
            logger,
            cache_path: None,
            preexists: false,
            _credentials: None,
            begun: false,
        });
        self.tasks.push(slot);
        self.events.call(
            &call,
            CallState::Queued,
            vec![
                ("name".into(), Json::Str("download".into())),
                ("callee".into(), Json::Str(name)),
                ("uri".into(), Json::Str(uri.to_string())),
            ],
        );
        self.tasks.len() - 1
    }

    /// Start a download: use the copy found earlier in the run or in the
    /// download cache, if any (for a workflow's downloads; a task looks first),
    /// or else get the downloader task ready to run. Whether to run it.
    fn begin_fetch(&mut self, t: usize) -> bool {
        let f = self.tasks[t].fetch.as_ref().expect("a download");
        let (uri, directory, logger) = (f.uri.clone(), f.directory, f.logger.clone());
        if matches!(f.waiter, Waiter::Workflow(_))
            && let Some(p) = self.cache.get_download(&uri, directory, Some(&logger))
        {
            self.fetch_ended(t, Ok((true, p)));
            return false;
        }
        let cache_path = self.cache.download_cacheable(&uri, directory);
        let preexists = cache_path.as_deref().is_some_and(exists);
        if cache_path.is_some() && !preexists {
            // in a holding area in the cache directory, from where it can move
            // into the cache atomically
            self.tasks[t].parent_dir = Some(py::join(self.cache.download_dir(), "ops"));
        }
        download::log_start(&logger, &uri, directory);
        match download::downloader(&self.settings, &logger, &uri, directory) {
            Ok(d) => {
                let slot = &mut self.tasks[t];
                slot.task = d.task;
                slot.inputs = d.inputs;
                let f = slot.fetch.as_mut().expect("a download");
                f._credentials = d.credentials;
                f.cache_path = cache_path;
                f.preexists = preexists;
                true
            }
            Err(e) => {
                let mut fields = vec![("uri".to_string(), Json::Str(uri.clone()))];
                fields.extend(error_fields(&e));
                logger.error(super::log::Msg::structured("downloader error", fields));
                let mut failed =
                    RunError::new(Class::DownloadFailed, format!("unable to download {uri}"));
                failed.cause = Some(Box::new(e));
                self.fetch_ended(t, Err(failed));
                false
            }
        }
    }

    /// The downloader task ended: the rest of `run_cached`, putting what it
    /// downloaded into the download cache. Whether it came from the cache, and
    /// the local copy.
    fn downloaded(
        &mut self,
        t: usize,
        result: Result<Env, RunError>,
    ) -> Result<(bool, String), RunError> {
        let f = self.tasks[t].fetch.as_ref().expect("a download");
        let outputs = result.map_err(|e| download::failed(&f.uri, e))?;
        let name = if f.directory { "directory" } else { "file" };
        let filename = outputs
            .resolve(name)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        download::log_done(&f.logger, &f.uri, f.directory, &filename);
        if f.preexists {
            f.logger.warning(msg!(
                "ignored a previously-cached download, which remains in the cache",
                uri = f.uri,
                downloaded = filename,
                cache_path = f.cache_path.clone().unwrap_or_default()
            ));
            self.cache.memo_download(&f.uri, &filename, f.directory);
            return Ok((false, filename));
        }
        let real = py::realpath(&filename).to_string_lossy().into_owned();
        let p = self
            .cache
            .put_download(&f.uri, &real, f.directory, Some(&f.logger))?;
        Ok((false, p))
    }

    /// Whether the timestamped run directory a download would make now (in the
    /// download cache's `ops/`) exists already, as when another download of
    /// the same kind started this second; miniwdl's thread then sleeps half a
    /// second and tries again.
    fn run_dir_taken(&self, t: usize) -> bool {
        let slot = &self.tasks[t];
        let Some(parent) = slot.parent_dir.as_deref() else {
            return false;
        };
        if parent.ends_with("/.") || parent.ends_with("/./") {
            return false;
        }
        let name = format!("{}_{}", LocalTime::now().compact(), slot.task.name);
        exists(&py::join(parent, &name))
    }

    /// Start the downloads whose run directories were taken, once it's time.
    fn retry_deferred(&mut self) {
        let now = Instant::now();
        let due: Vec<usize> = self
            .deferred
            .iter()
            .filter(|(at, _)| *at <= now)
            .map(|(_, t)| *t)
            .collect();
        self.deferred.retain(|(at, _)| *at > now);
        for t in due {
            if self.tasks[t].phase != Phase::Queued {
                continue;
            }
            if self.terminating || self.tasks[t].cancelled {
                self.task_ended(t, Err(RunError::terminated(true)));
            } else {
                self.start_task(t);
            }
        }
    }

    /// A download is over: pass the local copy (or the error) to the workflow or
    /// task it's for.
    fn fetch_ended(&mut self, t: usize, result: Result<(bool, String), RunError>) {
        let slot = &mut self.tasks[t];
        slot.phase = Phase::Finished;
        slot.run = None;
        slot.handle = None;
        if slot.has_slot {
            slot.has_slot = false;
            self.slots_used -= 1;
        }
        let fetch = slot.fetch.take().expect("a download");
        let call = slot.call.clone();
        let cancelled = slot.cancelled;
        match &result {
            Ok((cached, _)) => {
                let state = if *cached {
                    CallState::Cached
                } else {
                    CallState::Done
                };
                self.events.call(&call, state, vec![]);
            }
            Err(e) => {
                let state = if cancelled || e.root_cause().is_terminated() {
                    CallState::Cancelled
                } else {
                    CallState::Failed
                };
                self.events.call(&call, state, error_fields(e));
            }
        }
        match fetch.waiter {
            Waiter::Workflow(i) => self.wf_fetch_ended(i, &fetch, result),
            Waiter::Task(k) => self.task_fetch_ended(k, result),
        }
    }

    /// Download the URIs among a workflow's inputs, before it starts.
    fn download_wf_inputs(&mut self, i: usize) {
        let wf = self.wfs[i].run.workflow;
        let inputs = add_downloadable_defaults(&wf.interface.available_inputs, &self.wfs[i].inputs);
        let mut uris: Vec<(String, bool)> = Vec::new();
        for u in download::uris(&inputs) {
            if !uris.contains(&u) {
                uris.push(u);
            }
        }
        if uris.is_empty() {
            return;
        }
        self.wfs[i]
            .run
            .logger
            .notice(msg!("downloading input URIs", count = uris.len() as i64));
        self.wfs[i].downloads = Some(WfDownloads {
            pending: uris.into(),
            scheduled: 0,
            outstanding: 0,
            cached: 0,
            bytes: 0,
        });
        self.schedule_wf_downloads(i);
    }

    /// Queue more of a workflow's downloads, up to `download_concurrency`.
    fn schedule_wf_downloads(&mut self, i: usize) {
        let limit = match self.settings.download_concurrency {
            n if n <= 0 => usize::MAX,
            n => n as usize,
        };
        loop {
            let Some(d) = self.wfs[i].downloads.as_mut() else {
                return;
            };
            if d.outstanding >= limit {
                return;
            }
            let Some((uri, directory)) = d.pending.pop_front() else {
                return;
            };
            let n = d.scheduled;
            d.scheduled += 1;
            d.outstanding += 1;
            let wf = &self.wfs[i];
            let logger = wf.run.logger.clone();
            logger.info(msg!(
                if directory {
                    "schedule input directory download"
                } else {
                    "schedule input file download"
                },
                uri = uri
            ));
            let dir = py::join(&py::join(&wf.run.run_dir, "download"), &n.to_string());
            let call = match wf.call.as_str() {
                "." => format!("download/{n}"),
                c => format!("{c}/download/{n}"),
            };
            let prefix = logger.child(&format!("download{n}"));
            let key = self.add_fetch(
                &uri,
                directory,
                Waiter::Workflow(i),
                logger,
                prefix,
                py::join(&dir, "."),
                call,
            );
            self.queue.push_back(key);
        }
    }

    fn wf_fetch_ended(
        &mut self,
        i: usize,
        fetch: &Fetch,
        result: Result<(bool, String), RunError>,
    ) {
        let Some(d) = self.wfs[i].downloads.as_mut() else {
            // the workflow failed already
            return;
        };
        d.outstanding -= 1;
        match result {
            Ok((cached, filename)) => {
                if cached {
                    d.cached += 1;
                } else {
                    let bytes = pathsize(&filename).unwrap_or(0);
                    d.bytes += bytes;
                    self.wfs[i].run.logger.info(msg!(
                        "downloaded input",
                        uri = fetch.uri,
                        path = filename,
                        bytes = bytes as i64
                    ));
                }
            }
            Err(e) => {
                self.wfs[i].downloads = None;
                // cancel the downloads that haven't started, and stop everything
                // else
                let dropped: Vec<usize> = self
                    .queue
                    .iter()
                    .copied()
                    .filter(|&q| {
                        matches!(
                            self.tasks[q].fetch.as_ref().map(|f| f.waiter),
                            Some(Waiter::Workflow(w)) if w == i
                        )
                    })
                    .collect();
                self.queue.retain(|q| !dropped.contains(q));
                for q in dropped {
                    self.tasks[q].phase = Phase::Finished;
                    self.tasks[q].fetch = None;
                    let call = self.tasks[q].call.clone();
                    self.events.call(&call, CallState::Cancelled, vec![]);
                }
                self.abort(None, None);
                self.fail_workflow(i, e);
                return;
            }
        }
        if self.terminating {
            // A download that still ended well after the run began to stop
            // (it had finished already, or took its SIGTERM and exited 0)
            // doesn't start the next one: what hasn't started won't, and the
            // workflow fails in its turn once the last one going has ended.
            let d = self.wfs[i].downloads.as_mut().expect("downloading");
            d.pending.clear();
            if d.outstanding == 0 {
                self.wfs[i].downloads = None;
                self.wfs[i].dirty = true;
            }
            return;
        }
        let d = self.wfs[i].downloads.as_ref().expect("downloading");
        if d.outstanding == 0 && d.pending.is_empty() {
            let (cached, downloaded, bytes) = (d.cached, d.scheduled - d.cached, d.bytes);
            self.wfs[i].run.logger.notice(msg!(
                "processed input URIs",
                cached = cached as i64,
                downloaded = downloaded as i64,
                downloaded_bytes = bytes as i64
            ));
            self.wfs[i].downloads = None;
            self.wfs[i].dirty = true;
        } else {
            self.schedule_wf_downloads(i);
        }
    }

    /// Download a task's next input URI, unless it's been downloaded already in
    /// this run or is in the download cache; once they're all here, go on.
    fn next_task_download(&mut self, t: usize) {
        loop {
            let slot = &mut self.tasks[t];
            let logger = slot.run.as_ref().expect("run").logger.clone();
            let d = slot.downloads.as_mut().expect("downloading");
            let Some((uri, directory)) = d.uris.get(d.next).cloned() else {
                let d = slot.downloads.take().expect("downloading");
                if d.downloaded > 0 || d.cached > 0 {
                    logger.notice(msg!(
                        "processed input URIs",
                        downloaded = d.downloaded as i64,
                        downloaded_bytes = d.bytes as i64,
                        cached = d.cached as i64
                    ));
                }
                let local = d.local;
                let inputs = rewrite_env_paths(&d.inputs, &mut |p, dir| {
                    Ok(Some(
                        local
                            .get(&(p.to_string(), dir))
                            .cloned()
                            .unwrap_or_else(|| p.to_string()),
                    ))
                });
                slot.phase = Phase::Queued;
                match inputs {
                    Ok(inputs) => self.prepare_task(t, inputs),
                    Err(e) => self.task_failed(t, e),
                }
                return;
            };
            if self.terminating || slot.cancelled {
                self.task_failed(t, RunError::terminated(false));
                return;
            }
            logger.info(msg!(
                if directory {
                    "download input directory"
                } else {
                    "download input file"
                },
                uri = uri
            ));
            if let Some(p) = self.cache.get_download(&uri, directory, Some(&logger)) {
                let d = self.tasks[t].downloads.as_mut().expect("downloading");
                d.cached += 1;
                d.local.insert((uri, directory), p);
                d.next += 1;
                continue;
            }
            let slot = &self.tasks[t];
            let n = slot.downloads.as_ref().expect("downloading").downloaded;
            let dir = py::join(
                &py::join(&slot.run.as_ref().expect("run").run_dir, "download"),
                &n.to_string(),
            );
            let call = match slot.call.as_str() {
                "." => format!("download/{n}"),
                c => format!("{c}/download/{n}"),
            };
            let prefix = self.logger_prefix(t).child(&format!("download{n}"));
            let key = self.add_fetch(
                &uri,
                directory,
                Waiter::Task(t),
                logger,
                prefix,
                py::join(&dir, "."),
                call,
            );
            self.start_task(key);
            return;
        }
    }

    fn task_fetch_ended(&mut self, t: usize, result: Result<(bool, String), RunError>) {
        if self.tasks[t].phase != Phase::Downloading {
            return;
        }
        match result {
            Ok((cached, filename)) => {
                let slot = &mut self.tasks[t];
                let logger = slot.run.as_ref().expect("run").logger.clone();
                let d = slot.downloads.as_mut().expect("downloading");
                let (uri, directory) = d.uris[d.next].clone();
                if cached {
                    d.cached += 1;
                } else {
                    let bytes = pathsize(&filename).unwrap_or(0);
                    logger.info(msg!(
                        "downloaded input",
                        uri = uri,
                        path = filename,
                        bytes = bytes as i64
                    ));
                    d.downloaded += 1;
                    d.bytes += bytes;
                }
                d.local.insert((uri, directory), filename);
                d.next += 1;
                self.next_task_download(t);
            }
            Err(e) => self.task_failed(t, e),
        }
    }

    fn next_attempt(&mut self, t: usize) {
        if self.terminating || self.tasks[t].cancelled {
            self.task_failed(t, RunError::terminated(false));
            return;
        }
        self.tasks[t].attempt += 1;
        let begun = self.tasks[t].run.as_mut().expect("run").begin_attempt();
        match begun {
            Err(e) => self.task_failed(t, e),
            Ok(copies) if copies.is_empty() => self.ready_attempt(t),
            Ok(copies) => {
                if self.tasks[t].phase == Phase::Queued {
                    self.set_pending(t);
                }
                let stop = Stop::default();
                self.tasks[t].phase = Phase::Copying;
                self.tasks[t].copying = Some(stop.clone());
                let reporter = Reporter {
                    key: t,
                    tx: self.tx.clone(),
                };
                filework::copy_inputs(copies, stop, reporter);
            }
        }
    }

    /// Go on with a task's attempt, which has its inputs.
    fn ready_attempt(&mut self, t: usize) {
        let ready = self.tasks[t].run.as_mut().expect("run").ready_attempt();
        match ready {
            Err(e) => self.task_failed(t, e),
            // nothing to run
            Ok(false) => self.attempt_ended(t, AttemptEnd::Exited(0)),
            Ok(true) => {
                if self.backend.isolation() != Isolation::None && self.tasks[t].image.is_none() {
                    let (image, build) =
                        {
                            let c = self.tasks[t].run.as_ref().expect("run").container.borrow();
                            let image = c
                                .runtime
                                .docker
                                .clone()
                                .unwrap_or_else(|| "ubuntu:20.04".into());
                            let build = c.runtime.inline_dockerfile.clone().map(|dockerfile| {
                                DockerfileBuild {
                                    dockerfile,
                                    run_id: c.run_id.clone(),
                                    host_dir: c.host_dir.clone(),
                                    max_retries: c.runtime.max_retries.unwrap_or(0),
                                }
                            });
                            (image, build)
                        };
                    if build.is_some() && self.backend.builds_images() {
                        self.tasks[t].build = build;
                        self.request_resources(t);
                        return;
                    }
                    if self.tasks[t].phase == Phase::Queued {
                        self.set_pending(t);
                    }
                    self.tasks[t].phase = Phase::Image;
                    let reporter = Reporter {
                        key: t,
                        tx: self.tx.clone(),
                    };
                    self.backend.prepare_image(&image, reporter);
                } else {
                    self.request_resources(t);
                }
            }
        }
    }

    fn set_pending(&mut self, t: usize) {
        let call = self.tasks[t].call.clone();
        let attempt = self.tasks[t].attempt;
        if attempt == 1 {
            self.events.call(&call, CallState::Pending, vec![]);
        }
    }

    fn request_resources(&mut self, t: usize) {
        let (cpu, mem) = {
            let c = self.tasks[t].run.as_ref().expect("run").container.borrow();
            (
                c.runtime.cpu.unwrap_or(0),
                c.runtime.memory_reservation.unwrap_or(0),
            )
        };
        if self.tasks[t].phase == Phase::Queued {
            self.set_pending(t);
        }
        let slot = &mut self.tasks[t];
        slot.reserved = (cpu.min(self.limits.cpu), mem.min(self.limits.mem_bytes));
        slot.phase = Phase::Resources;
        slot.since = Instant::now();
        self.waiting_resources.push(t);
        self.admit();
    }

    /// Start the attempts waiting for CPUs and memory that fit (miniwdl's
    /// `_SubprocessScheduler`).
    fn admit(&mut self) {
        let mut i = 0;
        while i < self.waiting_resources.len() {
            let t = self.waiting_resources[i];
            if self.tasks[t].phase != Phase::Resources {
                self.waiting_resources.remove(i);
                continue;
            }
            let (cpu, mem) = self.tasks[t].reserved;
            // (on a cluster, the limits are the largest integer)
            let fits = |used: i64, more: i64, limit: i64| {
                used.checked_add(more).is_some_and(|n| n <= limit)
            };
            if fits(self.used_cpu, cpu, self.limits.cpu)
                && fits(self.used_mem, mem, self.limits.mem_bytes)
            {
                self.waiting_resources.remove(i);
                self.used_cpu += cpu;
                self.used_mem += mem;
                self.launch(t);
            } else {
                i += 1;
            }
        }
    }

    fn launch(&mut self, t: usize) {
        let slot = &mut self.tasks[t];
        let run = slot.run.as_ref().expect("run");
        run.logger.info(msg!(
            "provisioned",
            seconds_waited = slot.since.elapsed().as_secs() as i64,
            cpu = slot.reserved.0,
            mem_bytes = slot.reserved.1
        ));
        if let Some(build) = slot.build.take() {
            slot.phase = Phase::Building;
            let reporter = Reporter {
                key: t,
                tx: self.tx.clone(),
            };
            self.backend.build_image(build, reporter);
        } else {
            self.start(t);
        }
    }

    /// Give back the CPUs and memory a task's attempt had.
    fn release(&mut self, t: usize) {
        let slot = &mut self.tasks[t];
        self.used_cpu -= slot.reserved.0;
        self.used_mem -= slot.reserved.1;
        slot.reserved = (0, 0);
    }

    /// Start a task's attempt, which has its CPUs and memory and its image.
    fn start(&mut self, t: usize) {
        let slot = &mut self.tasks[t];
        slot.phase = Phase::Running;
        let run = slot.run.as_ref().expect("run");
        let image = slot.image.clone().unwrap_or_default();
        let launch = Launch::new(run, &self.settings, &image, self.backend.isolation());
        match launch {
            Ok(launch) => {
                let reporter = Reporter {
                    key: t,
                    tx: self.tx.clone(),
                };
                let handle = self.backend.start(launch, reporter);
                self.tasks[t].handle = Some(handle);
            }
            Err(e) => {
                self.release(t);
                self.attempt_ended(t, AttemptEnd::Failed(e));
            }
        }
    }

    /// Have a task's chores done on a thread of their own, then go on with
    /// `then` (at once, if there are none).
    fn tidy(&mut self, t: usize, chores: Chores, then: Then) {
        let slot = &mut self.tasks[t];
        slot.phase = Phase::Tidying;
        slot.then = Some(then);
        let reporter = Reporter {
            key: t,
            tx: self.tx.clone(),
        };
        if chores.is_empty() {
            reporter.tidied(Ok(()));
        } else {
            filework::tidy(chores, reporter);
        }
    }

    /// A task's command has ended, or couldn't be run.
    fn attempt_ended(&mut self, t: usize, end: AttemptEnd) {
        let chores = self.tasks[t].run.as_ref().expect("run").after_command();
        if chores.is_empty() {
            self.attempt_decided(t, end);
        } else {
            self.tidy(t, chores, Then::Ended(end));
        }
    }

    fn attempt_decided(&mut self, t: usize, end: AttemptEnd) {
        let terminating = self.terminating || self.tasks[t].cancelled;
        let out_of_memory = std::mem::take(&mut self.tasks[t].out_of_memory);
        let timed_out = std::mem::take(&mut self.tasks[t].timed_out);
        let slot = &mut self.tasks[t];
        let run = slot.run.as_mut().expect("run");
        match run.end_attempt(end, terminating) {
            Ok(Next::Succeeded) => {
                let started = Instant::now();
                let collected = run.collect_outputs(&self.cache);
                note_slow(&run.logger, "task outputs", started.elapsed());
                match collected {
                    Ok((outputs, chores)) => self.tidy(t, chores, Then::Finish(outputs)),
                    Err(e) => self.task_failed(t, e),
                }
            }
            Ok(Next::Retry(chores)) => {
                let call = self.tasks[t].call.clone();
                let attempt = self.tasks[t].attempt;
                let mut fields = vec![("attempt".into(), Json::Int(attempt.into()))];
                if out_of_memory {
                    fields.push(("out_of_memory".into(), Json::Bool(true)));
                    if let Some(new) = self.more_memory(t) {
                        fields.push(("memory_bytes".into(), Json::Int(new)));
                    }
                }
                if timed_out {
                    fields.push(("timed_out".into(), Json::Bool(true)));
                    if let Some(new) = self.more_time(t) {
                        fields.push(("time_minutes".into(), Json::Int(new)));
                    }
                }
                self.events.call(&call, CallState::Retrying, fields);
                self.tasks[t].ran_out = (out_of_memory, timed_out);
                if chores.is_empty() {
                    self.retry_attempt(t);
                } else {
                    self.tidy(t, chores, Then::Retry);
                }
            }
            Err(e) => self.task_failed(t, e),
        }
    }

    /// After an attempt of task `t` ran out of memory, ask for more for the
    /// next (`[task_runtime] memory_retry_multiplier`, up to `memory_max`, or
    /// the host's memory), returning how much.
    fn more_memory(&mut self, t: usize) -> Option<i64> {
        let multiplier = self.settings.memory_retry_multiplier;
        if multiplier <= 1.0 {
            return None;
        }
        let max = match self.settings.memory_max.trim() {
            "-1" => -1,
            s => match parse_byte_size(s) {
                Some(0) | None => self.limits.mem_bytes,
                Some(m) => m,
            },
        };
        let run = self.tasks[t].run.as_mut()?;
        match run.raise_memory(multiplier, max) {
            Some((old, new)) => {
                run.logger.warning(msg!(
                    "out of memory; the retry asks for more",
                    memory = old,
                    retry_memory = new
                ));
                Some(new)
            }
            None => {
                run.logger.warning(
                    "out of memory, but the retry can't ask for more (no runtime.memory, or at memory_max)",
                );
                None
            }
        }
    }

    /// After the job of an attempt of task `t` ran out of time, ask for more
    /// for the next (`[slurm] time_retry_multiplier`, up to
    /// `time_minutes_max`), returning how many minutes.
    fn more_time(&mut self, t: usize) -> Option<i64> {
        let multiplier = self.settings.slurm_time_retry_multiplier;
        if multiplier <= 1.0 {
            return None;
        }
        let max = self.settings.slurm_time_minutes_max;
        let run = self.tasks[t].run.as_mut()?;
        match run.raise_time(multiplier, max) {
            Some((old, new)) => {
                run.logger.warning(msg!(
                    "out of time; the retry asks for more",
                    time_minutes = old,
                    retry_time_minutes = new
                ));
                Some(new)
            }
            None => {
                run.logger.warning(
                    "out of time, but the retry can't ask for more (no time_minutes, or at time_minutes_max)",
                );
                None
            }
        }
    }

    /// Fail a task that has a run directory: log it and write `error.json`.
    fn task_failed(&mut self, t: usize, e: RunError) {
        let Some(run) = self.tasks[t].run.as_mut() else {
            self.task_ended(t, Err(e));
            return;
        };
        let (wrapper, chores) = run.fail_with_chores(e);
        if chores.is_empty() {
            run.failed();
            self.task_ended(t, Err(wrapper));
        } else {
            self.tidy(t, chores, Then::Failed(wrapper));
        }
    }

    fn task_ended(&mut self, t: usize, result: Result<Env, RunError>) {
        if self.tasks[t].fetch.is_some() {
            let result = self.downloaded(t, result);
            self.fetch_ended(t, result);
            return;
        }
        let slot = &mut self.tasks[t];
        if std::mem::take(&mut slot.claimed) {
            // (after the result went into the cache, if there is one)
            match &result {
                // its task failed: those who wait are told, and each runs it
                Err(e) if !(slot.cancelled || e.root_cause().is_terminated()) => {
                    self.claims.fail(&slot.cache_key);
                }
                // done, or stopped: one of those who wait takes the claim
                _ => self.claims.release(&slot.cache_key),
            }
        }
        if result.is_ok() && !slot.cached {
            self.claims.stored(&slot.cache_key);
        }
        slot.phase = Phase::Finished;
        slot.run = None;
        slot.handle = None;
        if slot.has_slot {
            slot.has_slot = false;
            self.slots_used -= 1;
        }
        let call = slot.call.clone();
        let cancelled = slot.cancelled;
        let cached = slot.cached;
        let parent = slot.parent.clone();
        match &result {
            Ok(_) => {
                let state = if cached {
                    CallState::Cached
                } else {
                    CallState::Done
                };
                self.events.call(&call, state, vec![]);
            }
            Err(e) => {
                let state = if cancelled || e.root_cause().is_terminated() {
                    CallState::Cancelled
                } else {
                    CallState::Failed
                };
                self.events.call(&call, state, error_fields(e));
            }
        }
        self.deliver(parent, result);
    }

    // ---- stopping ----

    /// Stop everything (miniwdl's termination flag): on a signal, a cancel
    /// request, or with `fail_fast`, once the run has failed.
    fn abort(&mut self, signal: Option<i32>, reason: Option<&str>) {
        if self.terminating {
            return;
        }
        self.terminating = true;
        let logger = self.top_logger.clone().unwrap_or_else(|| self.root.clone());
        match (signal, reason) {
            (Some(sig), _) => {
                self.aborted = true;
                logger.critical(msg!("aborting workflow", signal = i64::from(sig)));
            }
            (None, Some(reason)) => {
                self.aborted = true;
                logger.critical(msg!("aborting workflow", reason = reason));
            }
            (None, None) => logger.notice("aborting workflow"),
        }
        // (the pulls and builds of images that calls were waiting for)
        super::backend::stop_preparing();
        // calls that haven't started fail without a run directory
        while let Some(t) = self.queue.pop_front() {
            self.task_ended(t, Err(RunError::terminated(true)));
        }
        for (_, t) in std::mem::take(&mut self.deferred) {
            self.task_ended(t, Err(RunError::terminated(true)));
        }
        for t in 0..self.tasks.len() {
            match self.tasks[t].phase {
                Phase::Image | Phase::Resources | Phase::Claim => {
                    self.task_failed(t, RunError::terminated(true));
                }
                Phase::Building => {
                    self.release(t);
                    self.task_failed(t, RunError::terminated(true));
                }
                Phase::Running => {
                    if let Some(h) = &self.tasks[t].handle {
                        h.cancel();
                    }
                }
                Phase::Copying => {
                    if let Some(stop) = &self.tasks[t].copying {
                        stop.stop();
                    }
                }
                // (its download stops, which stops it; one doing its chores
                // goes on, or ends, when they're done, and one waiting for
                // the hook when that's stopped, with the pulls)
                Phase::Queued
                | Phase::Downloading
                | Phase::Hook
                | Phase::Tidying
                | Phase::Finished => {}
            }
        }
    }

    /// Cancel a call (and the calls within it) at a user's request.
    fn cancel_call(&mut self, call: &str) {
        let prefix = format!("{call}/");
        let targets: Vec<usize> = (0..self.tasks.len())
            .filter(|&t| {
                let c = &self.tasks[t].call;
                self.tasks[t].phase != Phase::Finished && (c == call || c.starts_with(&prefix))
            })
            .collect();
        for t in targets {
            self.tasks[t].cancelled = true;
            match self.tasks[t].phase {
                Phase::Queued => {
                    self.queue.retain(|&q| q != t);
                    self.deferred.retain(|&(_, q)| q != t);
                    self.task_ended(t, Err(RunError::terminated(false)));
                }
                Phase::Image | Phase::Resources | Phase::Claim => {
                    self.task_failed(t, RunError::terminated(false));
                }
                Phase::Building => {
                    self.release(t);
                    self.task_failed(t, RunError::terminated(false));
                }
                Phase::Running => {
                    if let Some(h) = &self.tasks[t].handle {
                        h.cancel();
                    }
                }
                Phase::Copying => {
                    if let Some(stop) = &self.tasks[t].copying {
                        stop.stop();
                    }
                }
                // (its download is cancelled too, which stops it; one doing
                // its chores goes on, or ends, when they're done, and one
                // waiting for the hook when that has answered)
                Phase::Downloading | Phase::Hook | Phase::Tidying | Phase::Finished => {}
            }
        }
        // (for the CPUs and memory of builds stopped)
        self.admit();
        // subworkflow calls still waiting for their turn
        for d in 0..self.depths.len() {
            let (dropped, kept): (VecDeque<Waiting>, VecDeque<Waiting>) =
                std::mem::take(&mut self.depths[d].waiting)
                    .into_iter()
                    .partition(|w| {
                        let c = self.call_path(w.wf, &w.ci.id);
                        c == call || c.starts_with(&prefix)
                    });
            self.depths[d].waiting = kept;
            for w in dropped {
                self.drop_subworkflow(w, Some(false));
            }
        }
    }
}

/// What the event stream says about a call when it first appears: its name in
/// the workflow, its callee's, and whether that's a workflow.
fn call_fields(call: &Call, subworkflow: bool) -> Vec<(String, Json)> {
    let mut fields = vec![
        ("name".into(), Json::Str(call.name.clone())),
        ("callee".into(), Json::Str(call.callee.name().to_string())),
    ];
    if subworkflow {
        fields.push(("subworkflow".into(), Json::Bool(true)));
    }
    fields
}

fn error_fields(e: &RunError) -> Vec<(String, Json)> {
    let root = e.root_cause();
    vec![
        ("error".into(), Json::Str(root.class_name().into())),
        ("message".into(), Json::Str(root.message.clone())),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::log::{Hub, Level};
    use super::*;

    /// Only an evaluation that took long is spoken of, with how long.
    #[test]
    fn slow_evaluations_are_noted() {
        let dir =
            std::env::temp_dir().join(format!("ugc-slow-{}", crate::runtime::fs::unique_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let hub = Hub::new(Level::Notice, false, true);
        let logger = hub.logger("wdl.w:w").child("t:call-big");
        let path = dir.join("task.log").to_string_lossy().into_owned();
        let file = logger.add_file(&path, false).unwrap();
        note_slow(&logger, "task outputs", Duration::from_millis(999));
        note_slow(&logger, "task outputs", Duration::from_millis(3140));
        note_slow(&logger, "workflow expressions", Duration::from_secs(1));
        hub.close(file);
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].ends_with(
                " wdl.w:w.t:call-big NOTICE slow evaluation held up the scheduler :: \
                 of: \"task outputs\", seconds: 3.1"
            ),
            "{text}"
        );
        assert!(
            lines[1].ends_with("of: \"workflow expressions\", seconds: 1.0"),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
