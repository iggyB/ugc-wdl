//! Running task commands: directly on this host ([`local`]), in Docker
//! containers ([`docker`]), with Podman or udocker ([`podman`]), with
//! Singularity/Apptainer ([`singularity`]), or as Slurm jobs ([`slurm`]).
//! The driver prepares a [`Launch`] on its own thread; the backend runs it on a
//! worker thread and reports back through a channel, since the task and its
//! logger stay with the driver.

pub mod docker;
mod kind;
pub mod local;
pub mod podman;
pub mod singularity;
pub mod slurm;
pub mod usage;

pub use kind::{BackendKind, UnknownBackend};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use std::os::unix::fs::MetadataExt;

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use super::container::{HostLimits, Mount, ReturnCodes, RuntimeValues};
use super::error::RunError;
use super::fs::{chmod_r_plus, original_open_files};
use super::log::{Level, Logger, Msg};
use super::settings::Settings;
use super::task::{AttemptEnd, TaskRun};
use crate::msg;

/// What a worker thread tells the driver about the task with this key.
#[derive(Debug)]
pub enum Report {
    /// A line for the task's log, or for a child of its logger.
    Log {
        key: usize,
        child: Option<&'static str>,
        level: Level,
        msg: Msg,
    },
    /// The image to run the task in is ready (the tag to use), or failed.
    Image {
        key: usize,
        result: Result<String, RunError>,
    },
    /// The command is waiting in a cluster's queue, with its job and the
    /// reason it's waiting, for the event stream.
    Queued {
        key: usize,
        fields: Vec<(String, Json)>,
    },
    /// The command started (with its job and where it runs, on a cluster).
    Running {
        key: usize,
        fields: Vec<(String, Json)>,
    },
    /// A cluster's account of how the command's job ended, for the event
    /// stream.
    JobEnded {
        key: usize,
        fields: Vec<(String, Json)>,
    },
    /// What the attempt used (CPU time, peak memory), for the event stream,
    /// sent just before [`Report::Exited`].
    Usage { key: usize, usage: usage::Usage },
    /// The attempt ended.
    Exited { key: usize, end: AttemptEnd },
    /// The task's inputs are copied into its working directory, or couldn't
    /// be (see [`super::filework`]).
    Copied {
        key: usize,
        result: Result<(), RunError>,
    },
    /// Another run's claim on the task's call cache key has come to something
    /// (see [`super::claim`]): look the key up again. `failed`: the holder's
    /// task failed, and the task is not to wait for another holder.
    Claim { key: usize, failed: bool },
    /// What the task hook printed, or why it failed (see [`super::hook`]).
    Hooked {
        key: usize,
        result: Result<String, RunError>,
    },
    /// The finished task's run directory is tidied, or couldn't be.
    Tidied {
        key: usize,
        result: Result<(), RunError>,
    },
}

/// Sends [`Report`]s for one task.
#[derive(Clone)]
pub struct Reporter {
    pub key: usize,
    pub tx: Sender<Report>,
}

impl Reporter {
    pub fn log(&self, level: Level, msg: impl Into<Msg>) {
        let _ = self.tx.send(Report::Log {
            key: self.key,
            child: None,
            level,
            msg: msg.into(),
        });
    }

    /// Log to a child of the task's logger.
    pub fn log_to(&self, child: &'static str, level: Level, msg: impl Into<Msg>) {
        let _ = self.tx.send(Report::Log {
            key: self.key,
            child: Some(child),
            level,
            msg: msg.into(),
        });
    }

    pub fn image(&self, result: Result<String, RunError>) {
        let _ = self.tx.send(Report::Image {
            key: self.key,
            result,
        });
    }

    pub fn running(&self) {
        self.running_with(Vec::new());
    }

    pub fn running_with(&self, fields: Vec<(String, Json)>) {
        let _ = self.tx.send(Report::Running {
            key: self.key,
            fields,
        });
    }

    pub fn queued(&self, fields: Vec<(String, Json)>) {
        let _ = self.tx.send(Report::Queued {
            key: self.key,
            fields,
        });
    }

    pub fn job_ended(&self, fields: Vec<(String, Json)>) {
        let _ = self.tx.send(Report::JobEnded {
            key: self.key,
            fields,
        });
    }

    pub fn usage(&self, usage: usage::Usage) {
        let _ = self.tx.send(Report::Usage {
            key: self.key,
            usage,
        });
    }

    pub fn exited(&self, end: AttemptEnd) {
        let _ = self.tx.send(Report::Exited { key: self.key, end });
    }

    pub fn copied(&self, result: Result<(), RunError>) {
        let _ = self.tx.send(Report::Copied {
            key: self.key,
            result,
        });
    }

    pub fn hooked(&self, result: Result<String, RunError>) {
        let _ = self.tx.send(Report::Hooked {
            key: self.key,
            result,
        });
    }

    pub fn tidied(&self, result: Result<(), RunError>) {
        let _ = self.tx.send(Report::Tidied {
            key: self.key,
            result,
        });
    }
}

/// A task's `runtime.inlineDockerfile`, to build its image from.
#[derive(Debug, Clone)]
pub struct DockerfileBuild {
    /// The lines, joined
    pub dockerfile: String,
    /// The call's run ID, which names the image
    pub run_id: String,
    /// The task's run directory, for the build's log
    pub host_dir: String,
    /// `runtime.maxRetries`, which a failed build is retried up to
    pub max_retries: i64,
}

/// Everything a backend needs to run one attempt of a task's command.
#[derive(Debug, Clone)]
pub struct Launch {
    pub run_id: String,
    /// The task's run directory.
    pub host_dir: String,
    pub host_work_dir: String,
    pub host_stdout: String,
    pub host_stderr: String,
    /// Where the run directory appears in the container.
    pub container_dir: String,
    /// The working directory's name (`work`, or `work2` and so on for retries).
    pub work_name: String,
    /// `[task_runtime] command_shell`
    pub command_shell: String,
    /// Environment variables for the command.
    pub env: Vec<(String, String)>,
    pub cpu: i64,
    pub memory_reservation: i64,
    pub memory_limit: i64,
    /// The image to run in: a Docker tag or digest, or a Singularity image
    /// file.
    pub image: String,
    pub mounts: Vec<Mount>,
    /// `--user uid:gid` (`[task_runtime] as_user`).
    pub user: Option<String>,
    /// Supplementary groups for the command.
    pub groups: Vec<String>,
    pub network: Option<String>,
    pub privileged: bool,
    /// Whether the task logs at DEBUG, so the container command should be
    /// verbose too.
    pub verbose: bool,
    /// Whether the task logs at INFO, so the command line backends follow
    /// their command's own log as miniwdl does, keeping their place in it in
    /// a `.offset` file beside it.
    pub follow_log: bool,
    /// Whether to give the files the command made to the invoking user
    /// afterwards (`[file_io] chown`).
    pub chown: bool,
    pub return_codes: Option<ReturnCodes>,
    /// All the runtime values, for what only some backends use.
    pub runtime: RuntimeValues,
}

impl Launch {
    /// Whether the command's exit status means success.
    pub fn success_exit_code(&self, code: i64) -> bool {
        match &self.return_codes {
            None => code == 0,
            Some(ReturnCodes::Any) => true,
            Some(ReturnCodes::One(c)) => code == *c,
            Some(ReturnCodes::List(l)) => l.contains(&code),
        }
    }

    /// Prepare an attempt of `task` (after [`TaskRun::begin_attempt`]): for
    /// containers, the mounts, and for Docker, the user and groups (miniwdl's
    /// `prepare_mounts` and `misc_config`), logging what the task should know.
    pub fn new(
        task: &TaskRun,
        settings: &Settings,
        image: &str,
        isolation: Isolation,
    ) -> Result<Launch, RunError> {
        let logger = &task.logger;
        let c = task.container.borrow();
        let rt = &c.runtime;
        let mut launch = Launch {
            run_id: task.run_id.clone(),
            host_dir: c.host_dir.clone(),
            host_work_dir: c.host_work_dir(),
            host_stdout: c.host_stdout_txt(),
            host_stderr: c.host_stderr_txt(),
            container_dir: c.container_dir.clone(),
            work_name: py::basename(&c.host_work_dir()).to_string(),
            command_shell: settings.command_shell.clone(),
            env: rt.env.clone(),
            cpu: rt.cpu.unwrap_or(0),
            memory_reservation: rt.memory_reservation.unwrap_or(0),
            memory_limit: rt.memory_limit.unwrap_or(0),
            image: image.to_string(),
            mounts: Vec::new(),
            user: None,
            groups: Vec::new(),
            network: None,
            privileged: false,
            verbose: logger.enabled(Level::Debug),
            follow_log: logger.enabled(Level::Info),
            chown: settings.chown,
            return_codes: rt.return_codes.clone(),
            runtime: rt.clone(),
        };
        match isolation {
            Isolation::None => return Ok(launch),
            Isolation::Docker => {}
            Isolation::Cli => {
                // miniwdl's cli_subprocess backends bind the run directory's
                // files first, then the inputs, which go in the working
                // directory
                let mut inputs = c.prepare_mounts()?;
                let files = inputs.split_off(inputs.len() - 4);
                let [command, stdout, stderr, work] =
                    <[Mount; 4]>::try_from(files).expect("command, stdout, stderr and work");
                launch.mounts = [stdout, stderr, work, command]
                    .into_iter()
                    .chain(inputs)
                    .collect();
                if rt.privileged == Some(true) {
                    logger.warning("runtime.privileged enabled (security & portability warning)");
                    launch.privileged = true;
                }
                return Ok(launch);
            }
        }

        // mounts
        if c.bind_input_files {
            // SAFETY: getegid has no preconditions.
            let egid = unsafe { libc::getegid() };
            for (host_path, _) in &c.input_path_map {
                let Ok(st) = std::fs::metadata(host_path.trim_end_matches('/')) else {
                    continue;
                };
                let mode = st.mode();
                if !(mode & 0o004 != 0 || (st.gid() == egid && mode & 0o040 != 0)) {
                    logger.warning(msg!(
                        "one or more input file(s) could be inaccessible to docker images that don't run as root; \
                         it may be necessary to `chmod g+r` them, or set --copy-input-files",
                        example_file = host_path
                    ));
                    break;
                }
            }
        }
        launch.mounts = c.prepare_mounts()?;
        for path in [
            py::join(&c.host_dir, "command"),
            c.host_stdout_txt(),
            c.host_stderr_txt(),
            c.host_work_dir(),
        ] {
            chmod_r_plus(&path, 0o660, 0o770)?;
        }

        // resources, user and groups
        if settings.as_user {
            // SAFETY: geteuid and getegid have no preconditions.
            let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
            if euid > 2147483647 || egid > 2147483647 {
                return Err(RunError::runtime(format!(
                    "cannot use --as-me with uid:gid {euid}:{egid} (Docker requires values in range 0-2147483647)"
                )));
            }
            let user = format!("{euid}:{egid}");
            logger.info(msg!("docker user", uid_gid = user.clone()));
            if euid == 0 {
                logger.warning(
                    "container command will run explicitly as root, since you are root and set --as-me",
                );
            }
            launch.user = Some(user);
        }
        // SAFETY: getegid has no preconditions.
        let egid = unsafe { libc::getegid() };
        if egid > 2147483647 {
            logger.warning(format!(
                "not adding supplementary group {egid} to container (exceeds Docker's 32-bit limit)"
            ));
        } else if egid == 0 {
            launch.groups = vec!["0".into()];
            logger.warning(
                "container command will run as a root/wheel group member, since this is your primary group (gid=0)",
            );
        } else {
            launch.groups = vec![egid.to_string()];
        }
        if rt.gpu == Some(true) {
            logger.warning(
                "ignoring runtime.gpu, but see https://miniwdl.readthedocs.io/en/latest/runner_reference.html#using-nvidia-gpu",
            );
        }
        if let Some(network) = &rt.docker_network {
            if settings.allow_networks.contains(network) {
                launch.network = Some(network.clone());
            } else {
                logger.warning(msg!(
                    "runtime.docker_network ignored; network name must appear in JSON list from config \
                     [docker_swarm] allow_networks / env MINIWDL__DOCKER_SWARM__ALLOW_NETWORKS",
                    docker_network = network.clone()
                ));
            }
        }
        if rt.privileged == Some(true) {
            logger.warning("runtime.privileged enabled (security & portability warning)");
            launch.privileged = true;
        }
        Ok(launch)
    }
}

/// What to stop when an attempt is cancelled.
#[derive(Debug, Clone)]
pub enum Target {
    /// A process group.
    Process(i32),
    /// A Docker container, by id.
    Container(String),
    /// A thread waiting for a Slurm job, which cancels it.
    Wake(slurm::Waker),
}

/// A running attempt, to cancel.
#[derive(Clone, Default)]
pub struct Handle {
    inner: Arc<HandleState>,
}

#[derive(Default)]
struct HandleState {
    cancelled: AtomicBool,
    target: Mutex<Option<Target>>,
    /// What else to do when the attempt is cancelled (see
    /// [`Handle::on_cancel`]).
    also: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Handle {
    pub fn cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Record what's running, returning false if the attempt was cancelled
    /// already (so the caller should stop it).
    pub fn set_target(&self, t: Target) -> bool {
        let mut target = self.inner.target.lock().expect("lock");
        *target = Some(t);
        !self.cancelled()
    }

    /// Forget what was running, once it has finished, so that cancelling
    /// doesn't signal a process ID that may have been reused.
    pub fn clear_target(&self) {
        *self.inner.target.lock().expect("lock") = None;
    }

    /// Have `also` done too if the attempt is cancelled (at once, if it has
    /// been), on the thread that cancels it: so it mustn't take long. For
    /// what stopping the target alone doesn't stop.
    pub fn on_cancel(&self, also: impl FnOnce() + Send + 'static) {
        let mut slot = self.inner.also.lock().expect("lock");
        if self.cancelled() {
            drop(slot);
            also();
        } else {
            *slot = Some(Box::new(also));
        }
    }

    /// Forget what [`Handle::on_cancel`] was given, once it no longer applies.
    pub fn clear_on_cancel(&self) {
        *self.inner.also.lock().expect("lock") = None;
    }

    /// Stop the attempt.
    pub fn cancel(&self) {
        if self.inner.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        let target = self.inner.target.lock().expect("lock").clone();
        match target {
            Some(Target::Process(pgid)) => local::kill_group(pgid, libc::SIGTERM),
            Some(Target::Container(id)) => docker::kill(&id),
            Some(Target::Wake(w)) => w.wake(),
            None => {}
        }
        let also = self.inner.also.lock().expect("lock").take();
        if let Some(also) = also {
            also();
        }
    }
}

/// Where a backend runs commands, which decides what [`Launch::new`]
/// prepares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// On this host, without an image.
    None,
    /// In a Docker container, as miniwdl's `docker_swarm` backend runs them.
    Docker,
    /// In a container that a command such as `singularity exec` starts, as
    /// miniwdl's `cli_subprocess` backends run them.
    Cli,
}

/// A way of running task commands.
pub trait Backend {
    /// The CPUs and memory tasks can have, altogether and each.
    fn host_limits(&self) -> HostLimits;

    /// Where commands run, and so whether they need an image.
    fn isolation(&self) -> Isolation;

    /// Get ready to run tasks, before the first task that runs (not from the
    /// call cache) evaluates its inputs. `logger` is that task's. It is tried
    /// again for later tasks if it fails (miniwdl's `global_init`).
    fn init(&self, _logger: &Logger) -> Result<(), RunError> {
        Ok(())
    }

    /// Get an image ready, reporting [`Report::Image`] when it is.
    fn prepare_image(&self, image: &str, reporter: Reporter);

    /// Whether it builds a task's image from its `runtime.inlineDockerfile`
    /// (Docker). The other backends, as miniwdl's do, ignore it and run the task
    /// in the default image.
    fn builds_images(&self) -> bool {
        false
    }

    /// Build a task's image from its `runtime.inlineDockerfile`, reporting
    /// [`Report::Image`] with its tag.
    fn build_image(&self, _build: DockerfileBuild, reporter: Reporter) {
        reporter.image(Err(RunError::runtime(
            "this backend doesn't build images from Dockerfiles",
        )));
    }

    /// Start an attempt, reporting [`Report::Running`] and then
    /// [`Report::Exited`].
    fn start(&self, launch: Launch, reporter: Reporter) -> Handle;
}

/// This host's CPUs and memory.
pub fn host_resources() -> HostLimits {
    let cpu = std::thread::available_parallelism().map_or(1, |n| n.get() as i64);
    // SAFETY: sysconf has no preconditions.
    let (pages, page_size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let mem_bytes = if pages > 0 && page_size > 0 {
        pages * page_size
    } else {
        i64::MAX
    };
    HostLimits { cpu, mem_bytes }
}

/// Quote a word for `sh` (Python's `shlex.quote`).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// The process groups of the commands that are preparing for tasks (pulling or
/// building an image). They run for the run's sake, not for one attempt of a
/// task, so cancelling attempts doesn't reach them.
static PREPARING: Mutex<Vec<i32>> = Mutex::new(Vec::new());
/// Set once the run is stopping: nothing more is prepared.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Run a command that prepares for tasks, giving it `input` on its standard
/// input, and wait for what it prints. It runs in a process group of its own,
/// which [`stop_preparing`] ends when the run stops; `partial` is a file it
/// makes, to remove if it doesn't succeed (a pull that was stopped half-way
/// mustn't leave half an image where the next run will take it for a whole
/// one).
pub(crate) fn prepare(
    cmd: &mut std::process::Command,
    input: Option<Vec<u8>>,
    partial: Option<&str>,
) -> std::io::Result<std::process::Output> {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    if STOPPING.load(Ordering::SeqCst) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "the run is stopping",
        ));
    }
    cmd.process_group(0)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let pgid = child.id() as i32;
    PREPARING.lock().expect("lock").push(pgid);
    // (the run began to stop between the look above and here)
    if STOPPING.load(Ordering::SeqCst) {
        local::kill_group(pgid, libc::SIGTERM);
    }
    let writer = input.map(|bytes| {
        let mut stdin = child.stdin.take().expect("stdin");
        std::thread::spawn(move || stdin.write_all(&bytes))
    });
    let output = child.wait_with_output();
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    if let Some(partial) = partial
        && !output.as_ref().is_ok_and(|o| o.status.success())
    {
        let _ = std::fs::remove_file(partial);
    }
    PREPARING.lock().expect("lock").retain(|p| *p != pgid);
    output
}

/// Stop the commands that are preparing for tasks, as the run stops, and give
/// them a few seconds to go (and their half-made files to be removed).
pub fn stop_preparing() {
    STOPPING.store(true, Ordering::SeqCst);
    let going = || PREPARING.lock().expect("lock").clone();
    for pgid in going() {
        local::kill_group(pgid, libc::SIGTERM);
    }
    let asked = std::time::Instant::now();
    while !going().is_empty() {
        if asked.elapsed() > std::time::Duration::from_secs(5) {
            for pgid in going() {
                local::kill_group(pgid, libc::SIGKILL);
            }
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// For a command that looks after tasks rather than running one (asking after
/// jobs and containers, stopping them, removing them): a process group of its
/// own. A Ctrl-C at the terminal goes to every process in the runner's group,
/// and would end these before they had stopped what the Ctrl-C was to stop.
pub(super) fn apart(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0)
}

/// Have a command that runs a task's own (in a container we start as a
/// process, on this host, or through `sbatch`, which passes limits on to the
/// job) start with the limit on open files that this process started with,
/// not the one it raised for itself.
pub(crate) fn with_original_limits(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let Some(before) = original_open_files() else {
        return;
    };
    // SAFETY: getrlimit and setrlimit are async-signal-safe, and the closure
    // touches nothing else.
    unsafe {
        cmd.pre_exec(move || {
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
                limit.rlim_cur = before as libc::rlim_t;
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }
            Ok(())
        });
    }
}
