//! Running task commands as Slurm jobs. `slurm_singularity` matches the
//! miniwdl-slurm plugin: each attempt is a batch job that runs the command in
//! `singularity exec`, as the Singularity backend does. `sbatch` runs in the
//! task's run directory, so the job's own output goes to `slurm-<job>.out`
//! there, and what `sbatch` prints goes to `slurm_singularity.log.txt`.
//! `slurm_local` runs the command directly on the node instead, as the local
//! backend does, for clusters that provide software with modules or conda.
//!
//! miniwdl-slurm waits for each job with its own `sbatch --wait`, which checks
//! on the job after 2 seconds, after 10, and then every 32 seconds. Here, one
//! thread follows all of the run's jobs with one `squeue` command at a time
//! (and `sacct` for jobs `squeue` no longer shows), soon after a job changes
//! state and less often while none do. `[slurm] wait = true` goes back to one
//! `sbatch --wait` per job.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use super::local::{kill_group, wait_group};
use super::singularity::{Images, exec_command, lines, tail};
use super::usage::{self, Usage};
use super::{Backend, BackendKind, Handle, Isolation, Launch, Reporter, Target, shell_quote};
use crate::msg;
use crate::runtime::container::{HostLimits, SlurmRuntime};
use crate::runtime::error::RunError;
use crate::runtime::log::{Level, Logger};
use crate::runtime::settings::Settings;
use crate::runtime::task::AttemptEnd;

pub struct Slurm {
    /// `slurm_singularity` or `slurm_local`, for log messages and file names.
    cli_name: &'static str,
    /// For `slurm_singularity`: its images, and `[singularity] run_options`.
    singularity: Option<(Arc<Images>, Vec<String>)>,
    /// `[slurm] extra_args`
    extra_args: Vec<String>,
    /// `[slurm] wait`
    wait: bool,
    /// `[slurm] scratch_env` and `scratch_mount`, if the first is set.
    scratch: Option<(String, String)>,
    tracker: Arc<Tracker>,
}

impl Slurm {
    pub fn new(settings: &Settings) -> Slurm {
        let singularity = (settings.backend == BackendKind::SlurmSingularity).then(|| {
            // Images go to a directory the compute nodes share, the current one
            // unless configured, rather than to Singularity's own cache, which
            // pulls on several nodes at once would corrupt.
            let cache = match settings.singularity_image_cache.as_str() {
                "" => py::join(&py::getcwd(), "miniwdl_singularity_cache"),
                dir => py::abspath(dir),
            };
            let images = Images::new("slurm_singularity", settings, Some(cache));
            (images, settings.singularity_run_options.clone())
        });
        Slurm {
            cli_name: settings.backend.name(),
            singularity,
            extra_args: settings.slurm_extra_args.clone(),
            wait: settings.slurm_wait,
            scratch: (!settings.slurm_scratch_env.is_empty()).then(|| {
                (
                    settings.slurm_scratch_env.clone(),
                    settings.slurm_scratch_mount.clone(),
                )
            }),
            tracker: Arc::new(Tracker {
                tx: Mutex::new(None),
                lost_after: u64::try_from(settings.slurm_lost_after)
                    .ok()
                    .filter(|&seconds| seconds > 0)
                    .map(Duration::from_secs),
            }),
        }
    }
}

impl Backend for Slurm {
    /// None: the cluster decides where each job fits, so the only limit on
    /// jobs at once is `[scheduler] task_concurrency`.
    fn host_limits(&self) -> HostLimits {
        HostLimits {
            cpu: i64::MAX,
            mem_bytes: i64::MAX,
        }
    }

    fn isolation(&self) -> Isolation {
        match self.singularity {
            Some(_) => Isolation::Cli,
            None => Isolation::None,
        }
    }

    fn init(&self, logger: &Logger) -> Result<(), RunError> {
        match &self.singularity {
            Some((images, _)) => images.init(logger),
            None => Ok(()),
        }
    }

    fn prepare_image(&self, image: &str, reporter: Reporter) {
        match &self.singularity {
            Some((images, _)) => images.prepare(image, reporter),
            None => reporter.image(Ok(image.to_string())),
        }
    }

    fn start(&self, launch: Launch, reporter: Reporter) -> Handle {
        let handle = Handle::default();
        let h = handle.clone();
        let job = JobSpec {
            cli_name: self.cli_name,
            singularity: self
                .singularity
                .as_ref()
                .map(|(images, options)| (images.exe().to_vec(), options.clone())),
            extra_args: self.extra_args.clone(),
            wait: self.wait,
            scratch: self.scratch.clone(),
            tracker: self.tracker.clone(),
        };
        std::thread::spawn(move || {
            let end = job.run(&launch, &reporter, &h);
            reporter.exited(end);
        });
        handle
    }
}

/// How to run one attempt as a job.
struct JobSpec {
    cli_name: &'static str,
    /// `[singularity] exe` and `run_options`, for `slurm_singularity`.
    singularity: Option<(Vec<String>, Vec<String>)>,
    extra_args: Vec<String>,
    wait: bool,
    scratch: Option<(String, String)>,
    tracker: Arc<Tracker>,
}

/// The job script that runs a task's container with the job's scratch
/// directory in it (`[slurm] scratch_env`): `argv` is the container command,
/// `var` the variable that names the directory on the node, and `mount`
/// where it goes in the container.
///
/// Only on the node is it known where the job's scratch directory is, so the
/// script looks there. If `var` names a writable directory that isn't memory
/// (tmpfs), the directory is bound at `mount` and `TMPDIR` set to that in
/// the container, so that what goes by `TMPDIR` stays on the node's disk
/// instead of the task's directory on the shared file system. Either way
/// the script says which, in the job's output.
fn scratch_script(argv: &[String], var: &str, mount: &str) -> String {
    let plain = quoted(argv);
    // (the options go right after the `exec` subcommand)
    let Some(exec) = argv.iter().position(|a| a == "exec") else {
        return format!("#!/bin/sh\nexec {plain}\n");
    };
    let (before, after) = (quoted(&argv[..=exec]), quoted(&argv[exec + 1..]));
    let mount = shell_quote(mount);
    format!(
        r#"#!/bin/sh
scratch="${{{var}:-}}"
if [ -z "$scratch" ]; then
  note="none ({var} is unset)"
elif [ ! -d "$scratch" ] || [ ! -w "$scratch" ]; then
  note="none ({var}=$scratch is not a writable directory)"
elif [ "$(stat -f -c %T "$scratch" 2>/dev/null || echo unknown)" = tmpfs ]; then
  note="none ({var}=$scratch is tmpfs, memory)"
else
  echo "[ugc-wdl] scratch: $scratch -> "{mount}" (TMPDIR)" >&2
  exec {before} --bind "$scratch":{mount} --env TMPDIR={mount} {after}
fi
echo "[ugc-wdl] scratch: $note" >&2
exec {plain}
"#
    )
}

/// The `sbatch` options for a task (miniwdl-slurm's `_slurm_invocation`, but
/// with the job script on standard input).
fn sbatch_args(
    wait: bool,
    run_id: &str,
    cpu: Option<i64>,
    memory: Option<i64>,
    slurm: &SlurmRuntime,
    extra_args: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec!["sbatch".into()];
    if wait {
        args.push("--wait".into());
    }
    // (one task, so that --cpus-per-task means what it says)
    args.extend(
        ["--parsable", "--job-name", run_id, "--ntasks", "1"]
            .iter()
            .map(|s| s.to_string()),
    );
    let mut add = |k: &str, v: String| {
        args.push(k.into());
        args.push(v);
    };
    let gpu = slurm.gpu_count.is_some();
    match (slurm.gpu_count, &slurm.gpu_type) {
        (Some(n), Some(t)) => add("--gres", format!("gpu:{t}:{n}")),
        (Some(n), None) => add("--gres", format!("gpu:{n}")),
        _ => {}
    }
    match (&slurm.account, &slurm.account_gpu) {
        (_, Some(a)) if gpu => add("--account", a.clone()),
        (Some(a), _) => add("--account", a.clone()),
        _ => {}
    }
    match (&slurm.partition, &slurm.partition_gpu) {
        (_, Some(p)) if gpu => add("--partition", p.clone()),
        (Some(p), _) => add("--partition", p.clone()),
        _ => {}
    }
    if let Some(cpu) = cpu {
        add("--cpus-per-task", cpu.to_string());
    }
    if let Some(bytes) = memory {
        // (in megabytes, rounded as Python's round() does)
        let mb = (bytes as f64 / (1024.0 * 1024.0)).round_ties_even();
        add("--mem", format!("{mb:.0}M"));
    }
    if let Some(minutes) = slurm.time_minutes {
        add("--time", minutes.to_string());
    }
    if let Some(c) = &slurm.constraint {
        add("--constraint", c.clone());
    }
    args.extend(extra_args.iter().cloned());
    args
}

fn quoted(words: &[String]) -> String {
    words
        .iter()
        .map(|w| shell_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A job `sbatch --parsable` submitted: its ID, and its cluster if it named
/// one (`ID;CLUSTER`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Job {
    id: String,
    cluster: Option<String>,
}

impl Job {
    /// The job in what `sbatch --parsable` printed: the last line that is a
    /// job ID. (Its standard error is there too, and a site's submit plugin
    /// can print notes on it.)
    fn parse(sbatch_output: &str) -> Option<Job> {
        sbatch_output.lines().rev().find_map(|line| {
            let text = py::strip(line);
            let (id, cluster) = match text.split_once(';') {
                Some((id, cluster)) => (id, Some(cluster.to_string())),
                None => (text, None),
            };
            (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| Job {
                id: id.to_string(),
                cluster,
            })
        })
    }

    /// `--clusters=CLUSTER`, if it has one.
    fn cluster_arg(&self) -> Option<String> {
        cluster_arg(self.cluster.as_deref())
    }

    fn fields(&self) -> Vec<(String, Json)> {
        let mut fields = vec![("job".to_string(), Json::Str(self.id.clone()))];
        if let Some(c) = &self.cluster {
            fields.push(("cluster".into(), Json::Str(c.clone())));
        }
        fields
    }
}

fn cluster_arg(cluster: Option<&str>) -> Option<String> {
    cluster.map(|c| format!("--clusters={c}"))
}

/// Cancel a job (as miniwdl-slurm does when the run stops).
fn scancel(job: &Job) {
    let mut cmd = Command::new("scancel");
    cmd.args(job.cluster_arg())
        .arg(&job.id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = super::apart(&mut cmd).status();
}

impl JobSpec {
    fn run(&self, launch: &Launch, reporter: &Reporter, handle: &Handle) -> AttemptEnd {
        let (command, tmpdir) = match &self.singularity {
            Some((exe, run_options)) => match exec_command(exe, run_options, launch, reporter) {
                Ok((argv, tmpdir)) => (JobCommand::Argv(argv), Some(tmpdir)),
                Err(e) => return AttemptEnd::Failed(e),
            },
            None => (JobCommand::Local, None),
        };
        let end = self.submit(launch, &command, reporter, handle);
        if let Some(tmpdir) = tmpdir {
            let _ = fs::remove_dir_all(tmpdir);
        }
        end
    }

    /// The job script, and how to log it.
    fn script(&self, launch: &Launch, command: &JobCommand) -> (String, String) {
        match command {
            JobCommand::Argv(argv) => {
                let script = match &self.scratch {
                    Some((var, mount)) => scratch_script(argv, var, mount),
                    None => format!("#!/bin/sh\nexec {}\n", quoted(argv)),
                };
                (script, quoted(argv))
            }
            JobCommand::Local => {
                // as the local backend runs it
                let run = format!(
                    "{} {} >> {} 2>> {}",
                    launch.command_shell,
                    shell_quote(&py::join(&launch.host_dir, "command")),
                    shell_quote(&launch.host_stdout),
                    shell_quote(&launch.host_stderr)
                );
                let mut script = format!(
                    "#!/bin/sh\ncd {} || exit 1\n",
                    shell_quote(&launch.host_work_dir)
                );
                for (k, v) in &launch.env {
                    script.push_str(&format!("export {k}={}\n", shell_quote(v)));
                }
                script.push_str(&format!("exec {run}\n"));
                (script, run)
            }
        }
    }

    fn submit(
        &self,
        launch: &Launch,
        command: &JobCommand,
        reporter: &Reporter,
        handle: &Handle,
    ) -> AttemptEnd {
        let os_error = |e: std::io::Error, path: &str| AttemptEnd::Failed(RunError::os(&e, path));
        let rt = &launch.runtime;
        let sbatch = sbatch_args(
            self.wait,
            &launch.run_id,
            rt.cpu,
            rt.memory_reservation,
            &rt.slurm,
            &self.extra_args,
        );
        let (script, job_command) = self.script(launch, command);
        reporter.log(
            Level::Info,
            format!("Slurm invocation: {} {job_command}", quoted(&sbatch)),
        );

        let log_path = py::join(&launch.host_dir, &format!("{}.log.txt", self.cli_name));
        let log = match fs::File::create(&log_path) {
            Ok(f) => f,
            Err(e) => return os_error(e, &log_path),
        };
        let log2 = match log.try_clone() {
            Ok(f) => f,
            Err(e) => return os_error(e, &log_path),
        };
        if handle.cancelled() {
            return AttemptEnd::Failed(RunError::terminated(true));
        }
        let mut submit = Command::new(&sbatch[0]);
        submit
            .args(&sbatch[1..])
            .current_dir(&launch.host_dir)
            .stdin(Stdio::piped())
            .stdout(log)
            .stderr(log2)
            .process_group(0);
        // (sbatch passes its limits on to the job)
        super::with_original_limits(&mut submit);
        let mut child = match submit.spawn() {
            Ok(c) => c,
            Err(e) => {
                return AttemptEnd::Failed(RunError::os(&e, &sbatch[0]));
            }
        };
        let pid = child.id() as i32;
        if let Some(mut stdin) = child.stdin.take() {
            // (sbatch stops reading if it fails, which wait_group reports)
            let _ = stdin.write_all(script.as_bytes());
        }
        if !handle.set_target(Target::Process(pid)) {
            kill_group(pid, libc::SIGTERM);
        }
        reporter.log(
            Level::Notice,
            msg!(
                format!("{} run", self.cli_name),
                pid = pid,
                log = log_path.clone()
            ),
        );
        if self.wait {
            reporter.running();
        }
        // what sbatch prints, logged every second (as miniwdl does) and at the
        // end
        let mut offset = 0;
        let mut last_tail = Instant::now();
        let waited = wait_group(&mut child, handle, || {
            if last_tail.elapsed() >= Duration::from_secs(1) {
                last_tail = Instant::now();
                tail(&log_path, &mut offset, reporter, self.cli_name, launch);
            }
        });
        tail(&log_path, &mut offset, reporter, self.cli_name, launch);
        handle.clear_target();
        let status = match waited {
            Ok((s, _)) => s,
            Err(e) => {
                return AttemptEnd::Failed(RunError::os_without_path(&e));
            }
        };
        let job = fs::read_to_string(&log_path)
            .ok()
            .and_then(|text| Job::parse(&text));
        if handle.cancelled() {
            if let Some(job) = &job {
                scancel(job);
            }
            return AttemptEnd::Failed(RunError::terminated(false));
        }
        if self.wait
            && status.success()
            && let Some(u) = job.as_ref().and_then(job_usage)
        {
            reporter.usage(u);
        }
        let printed = || {
            let text = fs::read_to_string(&log_path).unwrap_or_default();
            py::strip(&text).to_string()
        };
        // sbatch --wait exits as the job did, once it has printed the job's ID
        if self.wait && (status.success() || job.is_some()) {
            return AttemptEnd::Exited(
                status
                    .code()
                    .map(i64::from)
                    .or_else(|| status.signal().map(|s| -i64::from(s)))
                    .unwrap_or(-1),
            );
        }
        // otherwise sbatch failed to submit the job. That fails the task as
        // its command failing with sbatch's exit status would, which is how
        // miniwdl-slurm (with `sbatch --wait`) sees it; but the command hasn't
        // run, so `returnCodes` doesn't get to accept that status.
        if !status.success() {
            if let Some(job) = &job {
                scancel(job);
            }
            let code = status
                .code()
                .map(i64::from)
                .or_else(|| status.signal().map(|s| -i64::from(s)))
                .unwrap_or(-1);
            let mut e = RunError::command_failed(code, &launch.host_stderr, &launch.host_stdout);
            e.message = format!(
                "task command failed with exit status {code}, as sbatch couldn't submit the job: {}",
                printed()
            );
            return AttemptEnd::Failed(e);
        }
        let Some(job) = job else {
            return AttemptEnd::Failed(RunError::runtime(format!(
                "couldn't find the job ID in what sbatch printed: {}",
                printed()
            )));
        };
        self.follow(&job, launch, reporter, handle)
    }

    /// Wait for a submitted job to end.
    fn follow(
        &self,
        job: &Job,
        launch: &Launch,
        reporter: &Reporter,
        handle: &Handle,
    ) -> AttemptEnd {
        reporter.queued(job.fields());
        let (tx, updates) = mpsc::channel();
        // (so that cancelling the attempt cancels the job at once)
        if !handle.set_target(Target::Wake(Waker(tx.clone()))) {
            scancel(job);
            return AttemptEnd::Failed(RunError::terminated(false));
        }
        self.tracker.watch(job.clone(), tx);
        let mut trouble = String::new();
        loop {
            match updates.recv_timeout(Duration::from_secs(1)) {
                Ok(Update::Queued { state, reason }) => {
                    reporter.log(
                        Level::Verbose,
                        msg!(
                            "Slurm job waiting",
                            job = job.id.clone(),
                            state = state.clone(),
                            reason = reason.clone()
                        ),
                    );
                    let mut fields = job.fields();
                    fields.push(("slurm_state".into(), Json::Str(state)));
                    fields.push(("reason".into(), Json::Str(reason)));
                    reporter.queued(fields);
                }
                Ok(Update::Running { nodes }) => {
                    reporter.log(
                        Level::Info,
                        msg!(
                            "Slurm job running",
                            job = job.id.clone(),
                            nodes = nodes.clone()
                        ),
                    );
                    let mut fields = job.fields();
                    fields.push(("nodes".into(), Json::Str(nodes)));
                    reporter.running_with(fields);
                }
                Ok(Update::Ended(end)) => return outcome(job, &end, launch, reporter),
                Ok(Update::Lost(message)) => {
                    // (it may still be queued or running, where a retry
                    // would run beside it in this directory)
                    scancel(job);
                    return AttemptEnd::Failed(RunError::runtime(message));
                }
                Ok(Update::Trouble(message)) => {
                    if message != trouble {
                        reporter.log(Level::Warning, message.clone());
                        trouble = message;
                    }
                }
                Ok(Update::Cancel) => {
                    scancel(job);
                    return AttemptEnd::Failed(RunError::terminated(false));
                }
                Err(RecvTimeoutError::Timeout) => {
                    if handle.cancelled() {
                        scancel(job);
                        return AttemptEnd::Failed(RunError::terminated(false));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return AttemptEnd::Failed(RunError::runtime(format!(
                        "lost track of Slurm job {}",
                        job.id
                    )));
                }
            }
        }
    }
}

/// What a job runs.
enum JobCommand {
    /// A command line (`singularity exec ...`).
    Argv(Vec<String>),
    /// The task's command, directly on the node.
    Local,
}

/// The status `sbatch --wait` exits with, for a job's exit code (`STATUS:SIGNAL`):
/// its script's exit status, or 1 if a signal ended it.
fn job_status(exit_code: &str) -> i64 {
    let (status, signal) = exit_code.split_once(':').unwrap_or((exit_code, "0"));
    if signal.trim().parse::<i64>().unwrap_or(0) != 0 {
        return 1;
    }
    status.trim().parse().unwrap_or(1)
}

/// How an attempt ended, given how its job ended.
fn outcome(job: &Job, end: &JobEnd, launch: &Launch, reporter: &Reporter) -> AttemptEnd {
    let status = job_status(&end.exit_code);
    let mut fields = vec![
        ("job".to_string(), Json::Str(job.id.clone())),
        ("state".to_string(), Json::Str(end.state.clone())),
        ("exit_code".to_string(), Json::Str(end.exit_code.clone())),
    ];
    if !end.reason.is_empty() && end.reason != "None" {
        fields.push(("reason".into(), Json::Str(end.reason.clone())));
    }
    let level = match end.state.as_str() {
        "COMPLETED" | "FAILED" => Level::Info,
        _ => Level::Warning,
    };
    let oom = end.state == "OUT_OF_MEMORY";
    let timed_out = end.state == "TIMEOUT";
    match job_usage(job) {
        Some(mut u) => {
            u.out_of_memory = oom;
            u.timed_out = timed_out;
            reporter.usage(u);
        }
        None if oom || timed_out => reporter.usage(Usage {
            source: "slurm",
            out_of_memory: oom,
            timed_out,
            ..Usage::default()
        }),
        None => {}
    }
    reporter.job_ended(fields.clone());
    reporter.log(
        level,
        crate::runtime::log::Msg::structured("Slurm job ended", fields),
    );
    let mut e = match end.state.as_str() {
        // as sbatch --wait would exit
        "COMPLETED" | "FAILED" => return AttemptEnd::Exited(status),
        // the cluster's doing, so these count against runtime.preemptible
        "PREEMPTED" | "NODE_FAIL" | "BOOT_FAIL" => {
            RunError::interrupted(format!("Slurm job {} ended {}", job.id, end.state))
        }
        // TIMEOUT, OUT_OF_MEMORY, CANCELLED (by someone else), DEADLINE...
        state => {
            let mut e = RunError::command_failed(status, &launch.host_stderr, &launch.host_stdout);
            e.message = format!(
                "task command failed with exit status {status}, as Slurm job {} ended {state}",
                job.id
            );
            e
        }
    };
    // (in the error JSON, which has no message for CommandFailed)
    e.more_info.extend([
        ("slurm_job".to_string(), Json::Str(job.id.clone())),
        ("slurm_state".to_string(), Json::Str(end.state.clone())),
    ]);
    AttemptEnd::Failed(e)
}

// ---- following jobs ----

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JobEnd {
    state: String,
    /// `STATUS:SIGNAL`
    exit_code: String,
    reason: String,
}

/// News of a job, for the thread waiting for it.
#[derive(Debug, PartialEq, Eq)]
enum Update {
    /// Waiting to run (or to run again), and why.
    Queued {
        state: String,
        reason: String,
    },
    Running {
        nodes: String,
    },
    Ended(JobEnd),
    /// Slurm has no record of the job.
    Lost(String),
    /// Slurm couldn't say how the job is doing, this time.
    Trouble(String),
    /// The attempt was cancelled (from [`Waker`]).
    Cancel,
}

/// Wakes the thread waiting for a job, when its attempt is cancelled.
#[derive(Debug, Clone)]
pub struct Waker(Sender<Update>);

impl Waker {
    pub(super) fn wake(&self) {
        let _ = self.0.send(Update::Cancel);
    }
}

/// A job's line of `squeue` (or `sacct`) output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    state: String,
    exit_code: String,
    nodes: String,
    reason: String,
}

/// The kinds of job state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Running,
    Ended,
}

fn phase(state: &str) -> Phase {
    match state {
        "PENDING" | "REQUEUED" | "REQUEUE_HOLD" | "REQUEUE_FED" | "SPECIAL_EXIT"
        | "RESV_DEL_HOLD" => Phase::Waiting,
        "COMPLETED" | "FAILED" | "CANCELLED" | "TIMEOUT" | "OUT_OF_MEMORY" | "NODE_FAIL"
        | "PREEMPTED" | "BOOT_FAIL" | "DEADLINE" | "REVOKED" => Phase::Ended,
        // RUNNING, CONFIGURING, COMPLETING, SUSPENDED, STOPPED, SIGNALING,
        // STAGE_OUT, RESIZING...
        _ => Phase::Running,
    }
}

const SQUEUE_FORMAT: &str = "--Format=JobID:|,State:|,exit_code:|,NodeList:|,Reason:";

/// Parse `squeue --Format=JobID:|,State:|,exit_code:|,NodeList:|,Reason:`
/// output (or `sacct --parsable2` output in the same order, without reasons).
fn parse_rows(text: &str) -> HashMap<String, Row> {
    let mut rows = HashMap::new();
    for line in text.lines() {
        let mut parts = line.splitn(5, '|');
        let (Some(id), Some(state), Some(exit_code)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // (sacct says "CANCELLED by UID")
        let state = state.split_whitespace().next().unwrap_or("").to_string();
        rows.insert(
            id.to_string(),
            Row {
                state,
                exit_code: exit_code.trim().to_string(),
                nodes: parts.next().unwrap_or("").trim().to_string(),
                reason: parts.next().unwrap_or("").trim().to_string(),
            },
        );
    }
    rows
}

/// Run a Slurm command, returning its output or an error message.
fn slurm_command(argv: &[String]) -> Result<String, String> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).stdin(Stdio::null());
    let out = super::apart(&mut cmd)
        .output()
        .map_err(|e| format!("couldn't run {}: {e}", argv[0]))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    // squeue asked about a single job it has forgotten
    if argv[0] == "squeue" && stderr.contains("Invalid job id") {
        return Ok(String::new());
    }
    Err(format!(
        "{} failed: {}",
        argv[0],
        lines(stderr.as_bytes()).join(" ")
    ))
}

fn squeue(ids: &[&str], cluster: Option<&str>) -> Result<HashMap<String, Row>, String> {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let mut argv: Vec<String> = vec![
        "squeue".into(),
        "--noheader".into(),
        "--states=all".into(),
        format!("--user={uid}"),
        format!("--jobs={}", ids.join(",")),
    ];
    argv.extend(cluster_arg(cluster));
    argv.push(SQUEUE_FORMAT.into());
    slurm_command(&argv).map(|text| parse_rows(&text))
}

fn sacct(ids: &[&str], cluster: Option<&str>) -> Result<HashMap<String, Row>, String> {
    let mut argv: Vec<String> = vec![
        "sacct".into(),
        "--noheader".into(),
        "--parsable2".into(),
        "--allocations".into(),
        format!("--jobs={}", ids.join(",")),
    ];
    argv.extend(cluster_arg(cluster));
    argv.push("--format=JobIDRaw,State,ExitCode,NodeList".into());
    slurm_command(&argv).map(|text| parse_rows(&text))
}

/// Whether `sacct` has said, when asked about a job's usage, that there's no
/// accounting to ask, so that it isn't asked again.
static NO_ACCOUNTING: AtomicBool = AtomicBool::new(false);

/// Whether the way `sacct` failed means there's no accounting to ask (it's
/// not installed, or the cluster keeps none), not that it failed this once (a
/// database that didn't answer in time, a signal).
fn no_accounting(error: &str) -> bool {
    error.starts_with("couldn't run ") || error.contains("accounting storage is disabled")
}

/// What an ended job used, as `sacct` has it.
fn job_usage(job: &Job) -> Option<Usage> {
    if NO_ACCOUNTING.load(Ordering::Relaxed) {
        return None;
    }
    let mut argv: Vec<String> = vec![
        "sacct".into(),
        "--noheader".into(),
        "--parsable2".into(),
        format!("--jobs={}", job.id),
    ];
    argv.extend(cluster_arg(job.cluster.as_deref()));
    argv.push("--format=JobIDRaw,MaxRSS,TotalCPU,ElapsedRaw".into());
    match slurm_command(&argv) {
        Ok(text) => usage::parse_sacct(&text, &job.id),
        Err(e) => {
            if no_accounting(&e) {
                NO_ACCOUNTING.store(true, Ordering::Relaxed);
            }
            None
        }
    }
}

/// Follows the run's jobs, on a thread started for the first one.
struct Tracker {
    tx: Mutex<Option<Sender<Watch>>>,
    /// `[slurm] lost_after`, if set.
    lost_after: Option<Duration>,
}

struct Watch {
    job: Job,
    tx: Sender<Update>,
}

impl Tracker {
    /// Send news of `job` to `tx`.
    fn watch(&self, job: Job, tx: Sender<Update>) {
        let mut sender = self.tx.lock().expect("lock");
        let mut watch = Watch { job, tx };
        if let Some(s) = sender.as_ref() {
            match s.send(watch) {
                Ok(()) => return,
                // (the thread stopped, which it shouldn't)
                Err(mpsc::SendError(w)) => watch = w,
            }
        }
        let (stx, srx) = mpsc::channel();
        let lost_after = self.lost_after;
        std::thread::spawn(move || follow_jobs(srx, &mut squeue, &mut sacct, lost_after));
        let _ = stx.send(watch);
        *sender = Some(stx);
    }
}

/// How often to ask Slurm about jobs: soon after one changes state, then less
/// often while none do.
const POLL_MIN: Duration = Duration::from_millis(500);
const POLL_MAX: Duration = Duration::from_secs(15);

struct Watched {
    tx: Sender<Update>,
    state: String,
    reason: String,
    /// Polls in a row that `squeue` didn't show the job.
    missing: u32,
    trouble: String,
    /// Since when `squeue` hasn't shown the job while the accounting has it
    /// as not ended.
    forgotten: Option<Instant>,
    /// How long that may go on before the job counts as lost (`[slurm]
    /// lost_after`): for ever, if not set.
    lost_after: Option<Duration>,
}

type Query<'a> = dyn FnMut(&[&str], Option<&str>) -> Result<HashMap<String, Row>, String> + 'a;

fn follow_jobs(
    rx: Receiver<Watch>,
    squeue: &mut Query,
    sacct: &mut Query,
    lost_after: Option<Duration>,
) {
    let mut jobs: HashMap<Job, Watched> = HashMap::new();
    let mut interval = POLL_MIN;
    let mut next_poll = Instant::now() + POLL_MIN;
    let add = |jobs: &mut HashMap<Job, Watched>, w: Watch| {
        jobs.insert(
            w.job,
            Watched {
                tx: w.tx,
                state: String::new(),
                reason: String::new(),
                missing: 0,
                trouble: String::new(),
                forgotten: None,
                lost_after,
            },
        );
    };
    loop {
        if jobs.is_empty() {
            match rx.recv() {
                Ok(w) => add(&mut jobs, w),
                Err(_) => return,
            }
            interval = POLL_MIN;
            next_poll = Instant::now() + POLL_MIN;
        }
        // take new jobs until the next poll
        loop {
            let now = Instant::now();
            if now >= next_poll {
                break;
            }
            match rx.recv_timeout(next_poll - now) {
                Ok(w) => {
                    add(&mut jobs, w);
                    interval = POLL_MIN;
                    next_poll = next_poll.min(now + POLL_MIN);
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let changed = poll(&mut jobs, squeue, sacct);
        interval = if changed {
            POLL_MIN
        } else {
            (interval * 3 / 2).min(POLL_MAX)
        };
        next_poll = Instant::now() + interval;
    }
}

/// Ask Slurm about the jobs, telling their threads what changed. Returns
/// whether any job changed state.
fn poll(jobs: &mut HashMap<Job, Watched>, squeue: &mut Query, sacct: &mut Query) -> bool {
    let mut changed = false;
    let mut done: Vec<Job> = Vec::new();
    let mut lost: Vec<Job> = Vec::new();
    let clusters: BTreeSet<Option<String>> = jobs.keys().map(|j| j.cluster.clone()).collect();
    for cluster in clusters {
        let mut in_cluster: Vec<Job> = jobs
            .keys()
            .filter(|j| j.cluster == cluster)
            .cloned()
            .collect();
        in_cluster.sort();
        let ids: Vec<&str> = in_cluster.iter().map(|j| j.id.as_str()).collect();
        match squeue(&ids, cluster.as_deref()) {
            Err(message) => {
                for job in &in_cluster {
                    let w = jobs.get_mut(job).expect("job");
                    if w.trouble != message {
                        w.trouble = message.clone();
                        if w.tx.send(Update::Trouble(message.clone())).is_err() {
                            done.push(job.clone());
                        }
                    }
                }
            }
            Ok(rows) => {
                for job in &in_cluster {
                    let w = jobs.get_mut(job).expect("job");
                    w.trouble.clear();
                    match rows.get(&job.id) {
                        Some(row) => {
                            w.missing = 0;
                            w.forgotten = None;
                            let (ended, c) = update(w, row);
                            changed |= c;
                            if ended {
                                done.push(job.clone());
                            }
                        }
                        // purged from slurmctld's memory (MinJobAge) before
                        // we saw it end, perhaps
                        None => {
                            w.missing += 1;
                            if w.missing >= 2 {
                                lost.push(job.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    let clusters: BTreeSet<Option<String>> = lost.iter().map(|j| j.cluster.clone()).collect();
    for cluster in clusters {
        let in_cluster: Vec<&Job> = lost.iter().filter(|j| j.cluster == cluster).collect();
        let ids: Vec<&str> = in_cluster.iter().map(|j| j.id.as_str()).collect();
        let found = sacct(&ids, cluster.as_deref());
        for job in in_cluster {
            let w = jobs.get_mut(job).expect("job");
            let row = found.as_ref().ok().and_then(|rows| rows.get(&job.id));
            match row {
                Some(row) if phase(&row.state) == Phase::Ended => {
                    update(w, row);
                    changed = true;
                    done.push(job.clone());
                }
                // slurmctld has forgotten the job, and the accounting hasn't
                // heard how it ended yet: ask again at the next poll
                Some(row) => {
                    let since = *w.forgotten.get_or_insert_with(Instant::now);
                    if w.lost_after.is_some_and(|limit| since.elapsed() >= limit) {
                        let _ = w.tx.send(Update::Lost(format!(
                            "lost track of Slurm job {}: squeue hasn't shown it for {} s, and \
                             sacct still says it's {} ([slurm] lost_after)",
                            job.id,
                            since.elapsed().as_secs(),
                            row.state
                        )));
                        done.push(job.clone());
                        continue;
                    }
                    let message = format!(
                        "squeue no longer shows Slurm job {}, and sacct says it's {}",
                        job.id, row.state
                    );
                    if w.trouble != message {
                        w.trouble = message.clone();
                        if w.tx.send(Update::Trouble(message)).is_err() {
                            done.push(job.clone());
                        }
                    }
                }
                None => {
                    let why = match &found {
                        Ok(_) => "neither squeue nor sacct shows it".to_string(),
                        Err(e) => format!("squeue no longer shows it, and {e}"),
                    };
                    let _ = w.tx.send(Update::Lost(format!(
                        "lost track of Slurm job {}: {why}",
                        job.id
                    )));
                    done.push(job.clone());
                }
            }
        }
    }
    for job in done {
        jobs.remove(&job);
    }
    changed
}

/// Tell a job's thread about its line of `squeue` output, returning whether the
/// job ended (or its thread stopped listening) and whether it changed state.
fn update(w: &mut Watched, row: &Row) -> (bool, bool) {
    let changed = row.state != w.state;
    let p = phase(&row.state);
    let sent = match p {
        Phase::Ended => {
            let _ = w.tx.send(Update::Ended(JobEnd {
                state: row.state.clone(),
                exit_code: row.exit_code.clone(),
                reason: row.reason.clone(),
            }));
            return (true, true);
        }
        Phase::Running if w.state.is_empty() || phase(&w.state) != Phase::Running => {
            w.tx.send(Update::Running {
                nodes: row.nodes.clone(),
            })
        }
        Phase::Waiting if changed || row.reason != w.reason => w.tx.send(Update::Queued {
            state: row.state.clone(),
            reason: row.reason.clone(),
        }),
        _ => Ok(()),
    };
    w.state = row.state.clone();
    w.reason = row.reason.clone();
    (sent.is_err(), changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sbatch_options() {
        let none = SlurmRuntime::default();
        assert_eq!(
            sbatch_args(false, "call-t", None, None, &none, &[]),
            strings(&[
                "sbatch",
                "--parsable",
                "--job-name",
                "call-t",
                "--ntasks",
                "1"
            ])
        );
        // as miniwdl-slurm puts them, with the GPU account and partition
        let slurm = SlurmRuntime {
            time_minutes: Some(90),
            account: Some("a".into()),
            account_gpu: Some("ag".into()),
            partition: Some("p".into()),
            partition_gpu: Some("pg".into()),
            gpu_count: Some(2),
            gpu_type: Some("a100".into()),
            constraint: Some("avx2".into()),
        };
        assert_eq!(
            sbatch_args(
                true,
                "call-t",
                Some(4),
                Some(3 * 1024 * 1024 * 1024 / 2),
                &slurm,
                &strings(&["--qos", "high"])
            ),
            strings(&[
                "sbatch",
                "--wait",
                "--parsable",
                "--job-name",
                "call-t",
                "--ntasks",
                "1",
                "--gres",
                "gpu:a100:2",
                "--account",
                "ag",
                "--partition",
                "pg",
                "--cpus-per-task",
                "4",
                "--mem",
                "1536M",
                "--time",
                "90",
                "--constraint",
                "avx2",
                "--qos",
                "high"
            ])
        );
        // without a GPU, the other account and partition; memory rounded half
        // to even, as Python rounds
        let slurm = SlurmRuntime {
            gpu_count: None,
            gpu_type: None,
            ..slurm
        };
        let args = sbatch_args(false, "t", None, Some(5 * 1024 * 1024 / 2), &slurm, &[]);
        assert_eq!(
            args[6..],
            strings(&[
                "--account",
                "a",
                "--partition",
                "p",
                "--mem",
                "2M",
                "--time",
                "90",
                "--constraint",
                "avx2"
            ])
        );
        let gpu = SlurmRuntime {
            gpu_count: Some(1),
            ..SlurmRuntime::default()
        };
        assert_eq!(
            sbatch_args(false, "t", None, None, &gpu, &[])[6..],
            strings(&["--gres", "gpu:1"])
        );
    }

    #[test]
    fn sacct_failures() {
        // no accounting to ask
        assert!(no_accounting(
            "sacct failed: Slurm accounting storage is disabled"
        ));
        assert!(no_accounting(
            "couldn't run sacct: No such file or directory (os error 2)"
        ));
        // this once
        assert!(!no_accounting(
            "sacct failed: sacct: error: slurmdbd: Getting response to message type: \
             DBD_GET_JOBS_COND"
        ));
        assert!(!no_accounting("sacct failed: "));
    }

    #[test]
    fn job_ids() {
        assert_eq!(
            Job::parse("12\n"),
            Some(Job {
                id: "12".into(),
                cluster: None
            })
        );
        assert_eq!(
            Job::parse("12;other\n"),
            Some(Job {
                id: "12".into(),
                cluster: Some("other".into())
            })
        );
        assert_eq!(
            Job::parse("sbatch: error: Batch job submission failed\n"),
            None
        );
        assert_eq!(Job::parse(""), None);
        // with what a submit plugin printed on standard error
        assert_eq!(
            Job::parse("sbatch: NOTE: 12 jobs are ahead of yours\n34;other\nsbatch: bye\n"),
            Some(Job {
                id: "34".into(),
                cluster: Some("other".into())
            })
        );
    }

    #[test]
    fn exit_statuses() {
        assert_eq!(job_status("0:0"), 0);
        assert_eq!(job_status("3:0"), 3);
        // a signal ended it
        assert_eq!(job_status("0:9"), 1);
        assert_eq!(job_status("0:15"), 1);
    }

    #[test]
    fn rows() {
        let squeue =
            "14|RUNNING|0:0|vm|None\n15|PENDING|0:0||BeginTime\n16|PENDING|0:0||Dependency\n";
        let rows = parse_rows(squeue);
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows["15"],
            Row {
                state: "PENDING".into(),
                exit_code: "0:0".into(),
                nodes: String::new(),
                reason: "BeginTime".into()
            }
        );
        let sacct = "CLUSTER: c\n7|CANCELLED by 0|0:15|vm\n8|COMPLETED|0:0|vm\n";
        let rows = parse_rows(sacct);
        assert_eq!(rows["7"].state, "CANCELLED");
        assert_eq!(rows["7"].exit_code, "0:15");
        assert_eq!(rows["8"].reason, "");
        assert_eq!(rows.len(), 2);
    }

    fn row(state: &str, exit_code: &str, nodes: &str, reason: &str) -> Row {
        Row {
            state: state.into(),
            exit_code: exit_code.into(),
            nodes: nodes.into(),
            reason: reason.into(),
        }
    }

    #[test]
    fn polls() {
        let job = |id: &str| Job {
            id: id.into(),
            cluster: None,
        };
        let mut jobs = HashMap::new();
        let mut receivers = HashMap::new();
        for id in ["1", "2", "3"] {
            let (tx, rx) = mpsc::channel();
            jobs.insert(
                job(id),
                Watched {
                    tx,
                    state: String::new(),
                    reason: String::new(),
                    missing: 0,
                    trouble: String::new(),
                    forgotten: None,
                    lost_after: None,
                },
            );
            receivers.insert(id, rx);
        }
        let mut sacct_calls = Vec::new();
        let mut sacct = |ids: &[&str], _: Option<&str>| {
            sacct_calls.push(ids.join(","));
            Ok(parse_rows("3|COMPLETED|0:0|vm\n"))
        };
        let mut squeue_rows = vec![
            Err("squeue failed: Socket timed out".to_string()),
            Ok(HashMap::from([
                ("1".to_string(), row("PENDING", "0:0", "", "Priority")),
                ("2".to_string(), row("RUNNING", "0:0", "vm", "None")),
            ])),
            Ok(HashMap::from([
                ("1".to_string(), row("PENDING", "0:0", "", "Resources")),
                (
                    "2".to_string(),
                    row("FAILED", "3:0", "vm", "NonZeroExitCode"),
                ),
            ])),
        ]
        .into_iter();
        let mut squeue = |ids: &[&str], _: Option<&str>| {
            assert!(ids.windows(2).all(|w| w[0] < w[1]));
            squeue_rows.next().unwrap()
        };

        assert!(!poll(&mut jobs, &mut squeue, &mut sacct));
        assert!(poll(&mut jobs, &mut squeue, &mut sacct));
        assert!(poll(&mut jobs, &mut squeue, &mut sacct));
        let got = |id: &str| receivers[id].try_iter().collect::<Vec<_>>();
        let trouble = Update::Trouble("squeue failed: Socket timed out".into());
        assert_eq!(
            got("1"),
            [
                trouble,
                Update::Queued {
                    state: "PENDING".into(),
                    reason: "Priority".into()
                },
                Update::Queued {
                    state: "PENDING".into(),
                    reason: "Resources".into()
                }
            ]
        );
        assert_eq!(
            got("2")[1..],
            [
                Update::Running { nodes: "vm".into() },
                Update::Ended(JobEnd {
                    state: "FAILED".into(),
                    exit_code: "3:0".into(),
                    reason: "NonZeroExitCode".into()
                })
            ]
        );
        // missing twice, so asked of sacct
        assert_eq!(
            got("3")[1..],
            [Update::Ended(JobEnd {
                state: "COMPLETED".into(),
                exit_code: "0:0".into(),
                reason: String::new()
            })]
        );
        assert_eq!(sacct_calls, ["3"]);
        assert_eq!(jobs.keys().collect::<Vec<_>>(), [&job("1")]);
    }

    /// With `[slurm] lost_after`, a job that squeue has stopped showing and
    /// sacct goes on calling running is given up after that long.
    #[test]
    fn gives_up_a_job_that_never_ends() {
        let job = Job {
            id: "7".into(),
            cluster: None,
        };
        let (tx, rx) = mpsc::channel();
        let mut jobs = HashMap::from([(
            job.clone(),
            Watched {
                tx,
                state: String::new(),
                reason: String::new(),
                missing: 0,
                trouble: String::new(),
                forgotten: None,
                lost_after: Some(Duration::from_millis(40)),
            },
        )]);
        let mut squeue = |_: &[&str], _: Option<&str>| Ok(HashMap::new());
        let mut sacct = |_: &[&str], _: Option<&str>| Ok(parse_rows("7|RUNNING|0:0|vm\n"));
        // missing once, then sacct says it's running
        for _ in 0..3 {
            assert!(!poll(&mut jobs, &mut squeue, &mut sacct));
            assert!(jobs.contains_key(&job));
        }
        std::thread::sleep(Duration::from_millis(60));
        poll(&mut jobs, &mut squeue, &mut sacct);
        assert!(jobs.is_empty());
        let last = rx.try_iter().last().unwrap();
        assert_eq!(
            last,
            Update::Lost(
                "lost track of Slurm job 7: squeue hasn't shown it for 0 s, and sacct still \
                 says it's RUNNING ([slurm] lost_after)"
                    .into()
            )
        );
    }

    /// A job that squeue has stopped showing is followed in sacct until
    /// sacct says it ended.
    #[test]
    fn polls_sacct_until_the_job_ends() {
        let job = Job {
            id: "7".into(),
            cluster: None,
        };
        let (tx, rx) = mpsc::channel();
        let mut jobs = HashMap::from([(
            job.clone(),
            Watched {
                tx,
                state: String::new(),
                reason: String::new(),
                missing: 0,
                trouble: String::new(),
                forgotten: None,
                lost_after: None,
            },
        )]);
        let mut squeue = |_: &[&str], _: Option<&str>| Ok(HashMap::new());
        let mut sacct_rows = [
            "7|RUNNING|0:0|vm\n",
            "7|RUNNING|0:0|vm\n",
            "7|FAILED|3:0|vm\n",
        ]
        .into_iter();
        let mut sacct = |_: &[&str], _: Option<&str>| Ok(parse_rows(sacct_rows.next().unwrap()));

        // missing once, then sacct twice says it's running
        for _ in 0..3 {
            assert!(!poll(&mut jobs, &mut squeue, &mut sacct));
            assert!(jobs.contains_key(&job));
        }
        assert!(poll(&mut jobs, &mut squeue, &mut sacct));
        assert!(jobs.is_empty());
        let got: Vec<Update> = rx.try_iter().collect();
        let trouble = || {
            Update::Trouble(
                "squeue no longer shows Slurm job 7, and sacct says it's RUNNING".into(),
            )
        };
        assert_eq!(
            got,
            [
                trouble(),
                trouble(),
                Update::Ended(JobEnd {
                    state: "FAILED".into(),
                    exit_code: "3:0".into(),
                    reason: String::new()
                })
            ]
        );
    }
}
