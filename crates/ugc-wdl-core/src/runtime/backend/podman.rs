//! Running task commands with Podman or udocker through their command lines,
//! as miniwdl's `podman` and `udocker` backends do (both, like `singularity`,
//! built on its `cli_subprocess` base): each image is pulled once per run, and
//! each command runs in `podman run` or `udocker run` with the task's files
//! bound in, with what it prints going to `podman.log.txt` or `udocker.log.txt`
//! in the task's run directory.

use std::collections::HashSet;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ugc_wdl_lang::py;

use super::singularity::{Measure, command, container_command, export_env, lines, run_exec};
use super::usage;
use super::{Backend, Handle, Isolation, Launch, Reporter, host_resources, shell_quote};
use crate::msg;
use crate::runtime::container::HostLimits;
use crate::runtime::error::{Class, RunError};
use crate::runtime::fs::unique_suffix;
use crate::runtime::log::{Level, Logger};
use crate::runtime::settings::Settings;
use crate::runtime::task::AttemptEnd;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Podman,
    Udocker,
}

pub struct CliContainer {
    shared: Arc<Shared>,
    limits: HostLimits,
}

struct Shared {
    flavor: Flavor,
    /// `[podman] exe` or `[udocker] exe`: the command, with any global options.
    exe: Vec<String>,
    /// `[udocker] run_options`
    run_options: Vec<String>,
    /// `[task_runtime] as_user`
    as_user: bool,
    /// The images pulled during this run.
    pulled: Mutex<HashSet<String>>,
    /// Held while pulling, so that only one image is pulled at a time.
    pull_lock: Mutex<()>,
    /// Whether [`CliContainer::init`] succeeded.
    initialized: Mutex<bool>,
    /// What Podman says of itself, once asked (see [`Shared::init`]).
    podman: Mutex<Podman>,
}

/// What `podman info` says that matters to how containers are run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Podman {
    /// Containers run in a user namespace, where root is the user Podman
    /// runs as.
    rootless: bool,
    /// The `podman` command is a client of a service, perhaps on another
    /// machine (as on macOS).
    remote: bool,
}

impl Podman {
    /// From the output of `podman info --format` with [`PODMAN_INFO`].
    fn parse(info: &str) -> Podman {
        let mut words = info.split_whitespace();
        Podman {
            rootless: words.next() == Some("true"),
            remote: words.next() == Some("true"),
        }
    }
}

const PODMAN_INFO: &str = "{{.Host.Security.Rootless}} {{.Host.ServiceIsRemote}}";

impl CliContainer {
    /// `container_backend = podman`
    pub fn podman(settings: &Settings) -> CliContainer {
        CliContainer::new(
            Flavor::Podman,
            settings.podman_exe.clone(),
            Vec::new(),
            settings,
        )
    }

    /// `container_backend = udocker`
    pub fn udocker(settings: &Settings) -> CliContainer {
        CliContainer::new(
            Flavor::Udocker,
            settings.udocker_exe.clone(),
            settings.udocker_run_options.clone(),
            settings,
        )
    }

    fn new(
        flavor: Flavor,
        exe: Vec<String>,
        run_options: Vec<String>,
        settings: &Settings,
    ) -> CliContainer {
        CliContainer {
            shared: Arc::new(Shared {
                flavor,
                exe,
                run_options,
                as_user: settings.as_user,
                pulled: Mutex::default(),
                pull_lock: Mutex::default(),
                initialized: Mutex::new(false),
                podman: Mutex::default(),
            }),
            limits: host_resources(),
        }
    }
}

impl Backend for CliContainer {
    fn host_limits(&self) -> HostLimits {
        self.limits
    }

    fn isolation(&self) -> Isolation {
        Isolation::Cli
    }

    fn init(&self, logger: &Logger) -> Result<(), RunError> {
        self.shared.init(logger)
    }

    fn prepare_image(&self, image: &str, reporter: Reporter) {
        let shared = self.shared.clone();
        let image = image.to_string();
        std::thread::spawn(move || {
            let result = shared.pull(&image, &reporter);
            reporter.image(result);
        });
    }

    fn start(&self, launch: Launch, reporter: Reporter) -> Handle {
        let handle = Handle::default();
        let h = handle.clone();
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let end = shared.run(&launch, &reporter, &h);
            reporter.exited(end);
        });
        handle
    }
}

/// Kill the container whose ID Podman has written, or is about to write, to
/// `cidfile`, without waiting for it.
fn kill_container(exe: Vec<String>, cidfile: String) {
    std::thread::spawn(move || {
        // (it may be being made just now: `podman run`, which was signalled
        // too, either stops before it is or goes on to make it)
        for _ in 0..30 {
            if let Ok(id) = std::fs::read_to_string(&cidfile)
                && !id.trim().is_empty()
            {
                let mut argv = exe.clone();
                argv.extend(["kill".into(), id.trim().to_string()]);
                let mut cmd = command(&argv);
                super::apart(&mut cmd);
                let _ = cmd.stdin(Stdio::null()).output();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
}

/// Python's exception for a command that couldn't start.
fn spawn_error(e: &std::io::Error, program: &str) -> RunError {
    RunError::os(e, program)
}

/// Check that sudo needs no password (miniwdl's `_sudo_canary`).
fn sudo_canary() -> Result<(), RunError> {
    let ok = std::process::Command::new("sudo")
        .args(["-n", "id"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    if ok {
        Ok(())
    } else {
        Err(RunError::runtime(
            "no-password sudo expired (required for Podman); see miniwdl/podman documentation \
             for workarounds",
        ))
    }
}

impl Shared {
    fn cli_name(&self) -> &'static str {
        match self.flavor {
            Flavor::Podman => "podman",
            Flavor::Udocker => "udocker",
        }
    }

    fn sudo(&self) -> bool {
        self.flavor == Flavor::Podman && self.exe.first().is_some_and(|e| e == "sudo")
    }

    /// Check the installation, once it succeeds (miniwdl's `global_init`).
    fn init(&self, logger: &Logger) -> Result<(), RunError> {
        let mut initialized = self.initialized.lock().expect("lock");
        if *initialized {
            return Ok(());
        }
        let mut argv = self.exe.clone();
        argv.push("--version".into());
        let output = command(&argv).stdin(Stdio::null()).output();
        match self.flavor {
            Flavor::Podman => {
                let output = output.map_err(|e| spawn_error(&e, &argv[0]))?;
                if !output.status.success() {
                    logger.error(msg!(argv.join(" "), stderr = lines(&output.stderr)));
                    let mut message = format!(
                        "Unable to check `{}`; verify Podman installation",
                        argv.join(" ")
                    );
                    if self.sudo() {
                        message.push_str(" with no-password sudo");
                    }
                    return Err(RunError::runtime(message));
                }
                let version = String::from_utf8_lossy(&output.stdout);
                logger.notice(msg!(
                    "Podman runtime initialized (BETA)",
                    podman_version = py::strip(&version)
                ));
                // (if it won't say, it's taken for what miniwdl takes it
                // for: a Podman of root's, on this machine)
                let mut argv = self.exe.clone();
                argv.extend(["info".into(), "--format".into(), PODMAN_INFO.into()]);
                if let Ok(info) = command(&argv).stdin(Stdio::null()).output()
                    && info.status.success()
                {
                    let podman = Podman::parse(&String::from_utf8_lossy(&info.stdout));
                    *self.podman.lock().expect("lock") = podman;
                    logger.debug(msg!(
                        "podman info",
                        rootless = podman.rootless,
                        remote = podman.remote
                    ));
                }
            }
            Flavor::Udocker => {
                let Some(output) = output.ok().filter(|o| o.status.success()) else {
                    return Err(RunError::runtime(format!(
                        "Unable to check `{}`; verify udocker installation",
                        argv.join(" ")
                    )));
                };
                logger.notice(msg!(
                    "udocker runtime initialized (BETA)",
                    udocker_version = lines(&output.stdout)
                ));
            }
        }
        *initialized = true;
        Ok(())
    }

    /// Pull an image unless this run has already (miniwdl's `_pull`).
    fn pull(&self, image: &str, reporter: &Reporter) -> Result<String, RunError> {
        let cli_name = self.cli_name();
        if self.sudo() {
            sudo_canary()?;
        }
        let already = || {
            let pulled = self.pulled.lock().expect("lock").contains(image);
            if pulled {
                reporter.log(
                    Level::Info,
                    msg!(format!("{cli_name} image already pulled"), image = image),
                );
            }
            pulled
        };
        if already() {
            return Ok(image.to_string());
        }
        let t0 = Instant::now();
        let _pulling = self.pull_lock.lock().expect("lock");
        let t1 = Instant::now();
        if already() {
            return Ok(image.to_string());
        }
        let mut argv = self.exe.clone();
        argv.extend(["pull".into(), image.to_string()]);
        reporter.log(
            Level::Info,
            msg!(format!("begin {cli_name} pull"), command = argv.join(" ")),
        );
        let output = super::prepare(&mut command(&argv), None, None)
            .map_err(|e| spawn_error(&e, &argv[0]))?;
        if !output.status.success() {
            reporter.log(
                Level::Error,
                msg!(
                    format!("{cli_name} pull failed"),
                    stderr = lines(&output.stderr),
                    stdout = lines(&output.stdout)
                ),
            );
            return Err(RunError::new(
                Class::DownloadFailed,
                format!("unable to download {image}"),
            ));
        }
        self.pulled.lock().expect("lock").insert(image.to_string());
        reporter.log(
            Level::Notice,
            msg!(
                format!("{cli_name} pull"),
                image = image,
                seconds_waited = (t1 - t0).as_secs(),
                seconds_pulling = t1.elapsed().as_secs()
            ),
        );
        Ok(image.to_string())
    }

    /// The `podman run` or `udocker run` command line before the binds and the
    /// image, which miniwdl logs, and the binds (miniwdl's `_run_invocation`).
    fn invocation(
        &self,
        launch: &Launch,
        reporter: &Reporter,
    ) -> Result<(Vec<String>, Vec<String>), RunError> {
        let mut args = self.exe.clone();
        let work = py::join(&launch.container_dir, "work");
        match self.flavor {
            Flavor::Podman => {
                args.extend(["run".into(), "--rm".into(), "--workdir".into(), work]);
                if self.sudo() {
                    sudo_canary()?;
                }
                if launch.cpu > 0 {
                    args.extend(["--cpus".into(), launch.cpu.to_string()]);
                }
                if launch.memory_limit > 0 {
                    args.extend(["--memory".into(), launch.memory_limit.to_string()]);
                }
                if self.as_user {
                    // SAFETY: geteuid and getegid have no preconditions.
                    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
                    if euid == 0 {
                        reporter.log(
                            Level::Warning,
                            "container command will run explicitly as root, since you are root \
                             and set --as-me",
                        );
                    }
                    args.extend(["--user".into(), format!("{euid}:{egid}")]);
                }
                if launch.privileged {
                    args.push("--privileged".into());
                }
            }
            Flavor::Udocker => {
                args.extend(["run".into(), "--workdir".into(), work]);
                args.extend(self.run_options.iter().cloned());
            }
        }
        let quoted: Vec<String> = args
            .iter()
            .chain(std::iter::once(&launch.image))
            .map(|a| shell_quote(a))
            .collect();
        reporter.log(
            Level::Info,
            msg!(
                format!("{} invocation", self.cli_name()),
                args = quoted.join(" "),
                binds = launch.mounts.len()
            ),
        );
        let mut binds = Vec::new();
        for m in &launch.mounts {
            if m.container_path.contains(':') || m.host_path.contains(':') {
                return Err(RunError::input(match self.flavor {
                    Flavor::Podman => "Podman input filenames cannot contain ':'",
                    Flavor::Udocker => "udocker input filenames cannot contain ':'",
                }));
            }
            binds.push("-v".into());
            let mut bind = format!("{}:{}", m.host_path, m.container_path);
            if !m.writable && self.flavor == Flavor::Podman {
                bind.push_str(":ro");
            }
            binds.push(bind);
        }
        Ok((args, binds))
    }

    fn run(&self, launch: &Launch, reporter: &Reporter, handle: &Handle) -> AttemptEnd {
        if let Err(e) = export_env(launch) {
            return AttemptEnd::Failed(e);
        }
        let (mut argv, binds) = match self.invocation(launch, reporter) {
            Ok(x) => x,
            Err(e) => return AttemptEnd::Failed(e),
        };
        // Podman runs containers outside our process tree, so the container's
        // shell reports its cgroup's counters on a file descriptor passed in
        // (which sudo wouldn't pass on, nor a client to its service);
        // udocker's run inside it
        let podman = *self.podman.lock().expect("lock");
        // So that the container can be found if it outlives `podman run`:
        // Podman deletes the file with the container.
        let cidfile = py::join(&launch.host_dir, "podman.cid");
        if self.flavor == Flavor::Podman {
            let _ = std::fs::remove_file(&cidfile);
            argv.extend(["--cidfile".into(), cidfile.clone()]);
        }
        let measure = match self.flavor {
            Flavor::Podman if !self.sudo() && !podman.remote => {
                argv.extend(["--preserve-fds".into(), "1".into()]);
                Measure::Probe(py::join(
                    &std::env::temp_dir().to_string_lossy(),
                    &format!("ugc-usage-{}", unique_suffix()),
                ))
            }
            Flavor::Podman => Measure::None,
            Flavor::Udocker => Measure::Rusage,
        };
        argv.extend(binds);
        argv.push(launch.image.clone());
        let mut command = container_command(launch);
        if matches!(measure, Measure::Probe(_)) {
            command[2] = usage::with_probe(&command[2], ">&3");
        }
        argv.extend(command);
        if self.flavor == Flavor::Podman {
            // The signal that stops `podman run` goes on to the container's
            // first process, which ignores it (as the first process of a
            // container does a signal it hasn't asked for), so the command
            // would have its ten seconds without knowing. The container is
            // killed instead, as Docker's are.
            let (exe, cidfile) = (self.exe.clone(), cidfile.clone());
            handle.on_cancel(move || kill_container(exe, cidfile));
        }
        let end = run_exec(&argv, launch, reporter, handle, self.cli_name(), measure);
        handle.clear_on_cancel();
        if self.flavor == Flavor::Podman {
            self.remove_container(&cidfile, reporter);
            self.chown(launch, reporter, podman);
        }
        end
    }

    /// Stop and remove the container if it's still there once `podman run` is
    /// gone. That's so after a cancelled attempt: the signal reaches the
    /// container's first process, which a container's first process ignores
    /// unless it has asked for it, and killing `podman run` leaves the
    /// container to itself.
    fn remove_container(&self, cidfile: &str, reporter: &Reporter) {
        let Ok(id) = std::fs::read_to_string(cidfile) else {
            return;
        };
        let _ = std::fs::remove_file(cidfile);
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        let mut argv = self.exe.clone();
        argv.extend(["rm".into(), "--force".into(), "--time".into(), "0".into()]);
        argv.push(id.to_string());
        let mut cmd = command(&argv);
        // (not to be interrupted with the run)
        super::apart(&mut cmd);
        let removed = cmd.stdin(Stdio::null()).output();
        if removed.is_ok_and(|o| o.status.success()) {
            reporter.log(
                Level::Info,
                msg!("removed the podman container left running", container = id),
            );
        }
    }

    /// Give the files the command made to the invoking user, with a container
    /// that runs as root (miniwdl's `_chown` for Podman).
    ///
    /// Two things aren't as in miniwdl. With a rootless Podman, the invoking
    /// user is root in the container, so that's whom the files are given to:
    /// giving them to the user's own number there, as miniwdl does, hands
    /// them to a subordinate user outside, and the task fails for the files
    /// it can no longer touch. And the run directory is bound as it's named,
    /// where miniwdl quotes it for a shell that isn't there, so that its
    /// chown fails for a directory with a space in its name.
    fn chown(&self, launch: &Launch, reporter: &Reporter, podman: Podman) {
        // SAFETY: geteuid and getegid have no preconditions.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        if !launch.chown || self.as_user || (euid == 0 && egid == 0) {
            return;
        }
        let (uid, gid) = if podman.rootless {
            (0, 0)
        } else {
            (euid, egid)
        };
        let paste = shell_quote(&py::join(&launch.container_dir, &launch.work_name));
        let script = chown_script(&paste, uid, gid);
        let mut argv = self.exe.clone();
        argv.extend([
            "run".into(),
            "--rm".into(),
            "-v".into(),
            format!("{}:{}", launch.host_dir, launch.container_dir),
            "alpine:3".into(),
            "/bin/ash".into(),
            "-eo".into(),
            "pipefail".into(),
            "-c".into(),
            script,
        ]);
        let failed = match command(&argv).stdin(Stdio::null()).output() {
            Ok(o) if o.status.success() => return,
            Ok(o) => lines(&o.stderr),
            Err(e) => vec![e.to_string()],
        };
        reporter.log(
            Level::Error,
            msg!(
                "post-task chown failed; try setting [file_io] chown = false",
                error = failed
            ),
        );
    }
}

/// The script giving the files under `dir` to `uid:gid`, as miniwdl's reads
/// (its line continuations leave runs of spaces).
fn chown_script(dir: &str, uid: u32, gid: u32) -> String {
    let gap = " ".repeat(13);
    format!(
        "(find {dir} -type d -print0 && find {dir} -type f -print0{gap}&& find {dir} -type l \
         -print0){gap}| xargs -0 -P 10 chown -Ph {uid}:{gid}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::container::Mount;

    #[test]
    fn what_podman_says_of_itself() {
        let rootless = Podman {
            rootless: true,
            remote: false,
        };
        assert_eq!(Podman::parse("true false\n"), rootless);
        let machine = Podman {
            rootless: true,
            remote: true,
        };
        assert_eq!(Podman::parse("true true\n"), machine);
        // root's, here: also when it doesn't say
        assert_eq!(Podman::parse("false false\n"), Podman::default());
        assert_eq!(Podman::parse(""), Podman::default());
        assert_eq!(Podman::parse("<no value> <no value>"), Podman::default());
    }

    fn launch() -> Launch {
        Launch {
            run_id: "call-t".into(),
            host_dir: "/runs/call-t".into(),
            host_work_dir: "/runs/call-t/work".into(),
            host_stdout: "/runs/call-t/stdout.txt".into(),
            host_stderr: "/runs/call-t/stderr.txt".into(),
            container_dir: "/mnt/miniwdl_task_container".into(),
            work_name: "work".into(),
            command_shell: "bash".into(),
            env: Vec::new(),
            cpu: 2,
            memory_reservation: 0,
            memory_limit: 1024,
            image: "ubuntu:20.04".into(),
            mounts: vec![
                Mount {
                    container_path: "/mnt/miniwdl_task_container/work".into(),
                    host_path: "/runs/call-t/work".into(),
                    writable: true,
                },
                Mount {
                    container_path: "/mnt/miniwdl_task_container/command".into(),
                    host_path: "/runs/call-t/command".into(),
                    writable: false,
                },
            ],
            user: None,
            groups: Vec::new(),
            network: None,
            privileged: true,
            verbose: false,
            follow_log: false,
            chown: true,
            return_codes: None,
            runtime: Default::default(),
        }
    }

    fn shared(flavor: Flavor, exe: &[&str], run_options: &[&str]) -> Shared {
        Shared {
            flavor,
            exe: exe.iter().map(|s| s.to_string()).collect(),
            run_options: run_options.iter().map(|s| s.to_string()).collect(),
            as_user: false,
            pulled: Mutex::default(),
            pull_lock: Mutex::default(),
            initialized: Mutex::new(false),
            podman: Mutex::default(),
        }
    }

    #[test]
    fn invocations() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let reporter = Reporter { key: 0, tx };
        let podman = shared(Flavor::Podman, &["podman"], &[]);
        let (args, binds) = podman.invocation(&launch(), &reporter).unwrap();
        assert_eq!(
            args.join(" "),
            "podman run --rm --workdir /mnt/miniwdl_task_container/work --cpus 2 --memory 1024 \
             --privileged"
        );
        assert_eq!(
            binds.join(" "),
            "-v /runs/call-t/work:/mnt/miniwdl_task_container/work \
             -v /runs/call-t/command:/mnt/miniwdl_task_container/command:ro"
        );
        let udocker = shared(Flavor::Udocker, &["udocker", "--allow-root"], &["--rm"]);
        let (args, binds) = udocker.invocation(&launch(), &reporter).unwrap();
        assert_eq!(
            args.join(" "),
            "udocker --allow-root run --workdir /mnt/miniwdl_task_container/work --rm"
        );
        assert_eq!(
            binds.join(" "),
            "-v /runs/call-t/work:/mnt/miniwdl_task_container/work \
             -v /runs/call-t/command:/mnt/miniwdl_task_container/command"
        );
        let mut colon = launch();
        colon.mounts[0].host_path = "/runs/a:b".into();
        let e = udocker.invocation(&colon, &reporter).unwrap_err();
        assert_eq!(e.message, "udocker input filenames cannot contain ':'");
    }

    #[test]
    fn chown_script_like_miniwdl() {
        assert_eq!(
            chown_script("P", 1, 2),
            "(find P -type d -print0 && find P -type f -print0             && find P -type l \
             -print0)             | xargs -0 -P 10 chown -Ph 1:2"
        );
    }
}
