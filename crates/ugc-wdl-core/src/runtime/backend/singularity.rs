//! Running task commands with Singularity or Apptainer through its command
//! line, as miniwdl's `singularity` backend does: each image is pulled from a
//! Docker registry to a SIF file, and each command runs in `singularity exec`
//! with the task's files bound in, with what it prints going to
//! `singularity.log.txt` in the task's run directory.
//!
//! Without `[singularity] image_cache`, miniwdl pulls the image again for every
//! task, to a temporary directory of the task's own; we pull each image once
//! per run, to one temporary directory deleted at the end of the run.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ugc_wdl_lang::py;

use super::local::{kill_group, wait_group};
use super::usage::{self, Usage};
use super::{Backend, Handle, Isolation, Launch, Reporter, Target, host_resources, shell_quote};
use crate::msg;
use crate::runtime::container::{HostLimits, Mount};
use crate::runtime::error::{Class, RunError};
use crate::runtime::fs::{exists, make_temp_dir};
use crate::runtime::log::{Level, Logger};
use crate::runtime::settings::Settings;
use crate::runtime::task::AttemptEnd;

pub struct Singularity {
    images: Arc<Images>,
    run_options: Vec<String>,
    limits: HostLimits,
}

/// Singularity's images: checking the installation, and pulling images to SIF
/// files (also for the Slurm backend).
pub(super) struct Images {
    /// The backend's name in log messages (`singularity`, or
    /// `slurm_singularity`).
    cli_name: &'static str,
    /// `[singularity] exe`
    exe: Vec<String>,
    /// `[singularity] image_cache`, absolute, if set.
    image_cache: Option<String>,
    /// Otherwise, the temporary directory for this run's images.
    temp_dir: OnceLock<Result<String, (&'static str, String)>>,
    /// The images pulled during this run.
    pulled: Mutex<HashSet<String>>,
    /// Held while pulling, so that only one image is pulled at a time.
    pull_lock: Mutex<()>,
    /// Whether [`Images::init`] succeeded.
    initialized: Mutex<bool>,
}

impl Drop for Images {
    fn drop(&mut self) {
        if let Some(Ok(dir)) = self.temp_dir.get() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Whether `name` is an executable on `PATH`.
pub(super) fn on_path(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            fs::metadata(dir.join(name))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

pub(super) fn command(argv: &[String]) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd
}

impl Singularity {
    pub fn new(settings: &Settings) -> Singularity {
        let image_cache = Some(&settings.singularity_image_cache)
            .filter(|d| !d.is_empty())
            .map(|d| py::abspath(d));
        Singularity {
            images: Images::new("singularity", settings, image_cache),
            run_options: settings.singularity_run_options.clone(),
            limits: host_resources(),
        }
    }
}

impl Backend for Singularity {
    fn host_limits(&self) -> HostLimits {
        self.limits
    }

    fn isolation(&self) -> Isolation {
        Isolation::Cli
    }

    fn init(&self, logger: &Logger) -> Result<(), RunError> {
        self.images.init(logger)
    }

    fn prepare_image(&self, image: &str, reporter: Reporter) {
        self.images.prepare(image, reporter);
    }

    fn start(&self, launch: Launch, reporter: Reporter) -> Handle {
        let handle = Handle::default();
        let h = handle.clone();
        let exe = self.images.exe.clone();
        let run_options = self.run_options.clone();
        std::thread::spawn(move || {
            let end = run(&exe, &run_options, &launch, &reporter, &h);
            reporter.exited(end);
        });
        handle
    }
}

/// The SIF file for an image (as miniwdl names it), in `dir`.
fn image_path(dir: &str, image: &str) -> (String, String) {
    let uri = format!("docker://{image}");
    let name = uri.replace(['/', ':'], "_");
    (py::join(dir, &format!("{name}.sif")), uri)
}

/// Lines of a command's output, for the log (Python's `s.strip().split("\n")`).
pub(super) fn lines(output: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(output);
    py::strip(&text).split('\n').map(str::to_string).collect()
}

impl Images {
    /// `image_cache` is the absolute directory to keep images in, if any.
    pub(super) fn new(
        cli_name: &'static str,
        settings: &Settings,
        image_cache: Option<String>,
    ) -> Arc<Images> {
        let mut exe = settings.singularity_exe.clone();
        // Apptainer installs `singularity` as an alias, but not always
        if exe == ["singularity"] && !on_path("singularity") && on_path("apptainer") {
            exe = vec!["apptainer".into()];
        }
        Arc::new(Images {
            cli_name,
            exe,
            image_cache,
            temp_dir: OnceLock::new(),
            pulled: Mutex::default(),
            pull_lock: Mutex::default(),
            initialized: Mutex::new(false),
        })
    }

    /// `[singularity] exe`, or `apptainer` in its place.
    pub(super) fn exe(&self) -> &[String] {
        &self.exe
    }

    /// Check the installation and make the image cache (miniwdl's
    /// `global_init`), once it succeeds.
    pub(super) fn init(&self, logger: &Logger) -> Result<(), RunError> {
        let mut initialized = self.initialized.lock().expect("lock");
        if *initialized {
            return Ok(());
        }
        let mut argv = self.exe.clone();
        argv.push("--version".into());
        let output = (argv.len() > 1)
            .then(|| command(&argv).stdin(Stdio::null()).output().ok())
            .flatten()
            .filter(|o| o.status.success());
        let Some(output) = output else {
            return Err(RunError::runtime(format!(
                "Unable to check `{}`; verify Singularity installation",
                argv.join(" ")
            )));
        };
        if let Some(dir) = &self.image_cache {
            fs::create_dir_all(dir).map_err(|e| RunError::os(&e, dir))?;
        }
        let version = String::from_utf8_lossy(&output.stdout);
        logger.notice(msg!(
            "Singularity runtime initialized (BETA)",
            singularity_version = py::strip(&version)
        ));
        *initialized = true;
        Ok(())
    }

    /// Pull an image on another thread, reporting [`Report::Image`] with its
    /// SIF file.
    ///
    /// [`Report::Image`]: super::Report::Image
    pub(super) fn prepare(self: &Arc<Self>, image: &str, reporter: Reporter) {
        let images = self.clone();
        let image = image.to_string();
        std::thread::spawn(move || {
            let result = images.pull(&image, &reporter);
            reporter.image(result);
        });
    }

    fn image_dir(&self) -> Result<String, RunError> {
        if let Some(dir) = &self.image_cache {
            return Ok(dir.clone());
        }
        self.temp_dir
            .get_or_init(|| {
                let tmp = std::env::temp_dir();
                let tmp = tmp.to_string_lossy();
                make_temp_dir(&tmp, "miniwdl_sif_")
                    .map_err(|e| (py::os_error_class(&e), py::os_error(&e, &tmp)))
            })
            .clone()
            .map_err(|(class, message)| RunError::new(Class::Other(class), message))
    }

    /// Pull an image to a SIF file unless it's there already, returning its
    /// path (miniwdl's `_pull`).
    fn pull(&self, image: &str, reporter: &Reporter) -> Result<String, RunError> {
        let (path, uri) = image_path(&self.image_dir()?, image);
        // (singularity writes the file once it's complete)
        let found = |path: &String| {
            if self.pulled.lock().expect("lock").contains(path) {
                reporter.log(
                    Level::Info,
                    msg!(
                        format!("{} image already pulled", self.cli_name),
                        image = path
                    ),
                );
            } else {
                reporter.log(
                    Level::Info,
                    msg!("Singularity SIF found in image cache directory", sif = path),
                );
            }
        };
        if exists(&path) {
            found(&path);
            return Ok(path);
        }
        let t0 = Instant::now();
        let _pulling = self.pull_lock.lock().expect("lock");
        let t1 = Instant::now();
        if exists(&path) {
            found(&path);
            return Ok(path);
        }
        let mut argv = self.exe.clone();
        argv.extend(["pull".into(), path.clone(), uri]);
        reporter.log(
            Level::Info,
            msg!(
                format!("begin {} pull", self.cli_name),
                command = argv.join(" ")
            ),
        );
        let failed = |stderr: Vec<String>, stdout: Vec<String>| {
            reporter.log(
                Level::Error,
                msg!(
                    format!("{} pull failed", self.cli_name),
                    stderr = stderr,
                    stdout = stdout
                ),
            );
            RunError::new(Class::DownloadFailed, format!("unable to download {path}"))
        };
        match super::prepare(&mut command(&argv), None, Some(&path)) {
            Ok(o) if o.status.success() => {}
            Ok(o) => return Err(failed(lines(&o.stderr), lines(&o.stdout))),
            Err(e) => return Err(failed(vec![e.to_string()], vec![String::new()])),
        }
        self.pulled.lock().expect("lock").insert(path.clone());
        reporter.log(
            Level::Notice,
            msg!(
                format!("{} pull", self.cli_name),
                image = path,
                seconds_waited = (t1 - t0).as_secs(),
                seconds_pulling = t1.elapsed().as_secs()
            ),
        );
        Ok(path)
    }
}

/// The `singularity exec` command line before the binds and the image, which
/// miniwdl logs, and the binds.
pub fn invocation(
    exe: &[String],
    run_options: &[String],
    launch: &Launch,
    mounts: &[Mount],
) -> Result<(Vec<String>, Vec<String>), RunError> {
    let mut args = exe.to_vec();
    if launch.verbose {
        args.push("--verbose".into());
    }
    args.extend([
        "exec".into(),
        "--pwd".into(),
        py::join(&launch.container_dir, "work"),
    ]);
    if launch.privileged {
        args.extend(["--add-caps".into(), "all".into()]);
    }
    args.extend(run_options.iter().cloned());
    let mut binds = Vec::new();
    for m in mounts {
        if m.container_path.contains(':') || m.host_path.contains(':') {
            return Err(RunError::input(
                "Singularity input filenames cannot contain ':'",
            ));
        }
        binds.push("--bind".into());
        let mut bind = format!("{}:{}", m.host_path, m.container_path);
        if !m.writable {
            bind.push_str(":ro");
        }
        binds.push(bind);
    }
    Ok((args, binds))
}

/// Log the complete lines added to a file since `offset`, to the child logger
/// `child`; with `launch.follow_log`, also keep the offset in `<path>.offset`
/// as miniwdl's log follower (Pygtail) does.
pub(super) fn tail(
    path: &str,
    offset: &mut u64,
    reporter: &Reporter,
    child: &'static str,
    launch: &Launch,
) {
    let Ok(mut f) = fs::File::open(path) else {
        return;
    };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(*offset)).is_err() || f.read_to_end(&mut buf).is_err() {
        return;
    }
    let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    for line in buf[..complete].split_inclusive(|b| *b == b'\n') {
        *offset += line.len() as u64;
        let text = String::from_utf8_lossy(line);
        reporter.log_to(child, Level::Info, text.trim_end().to_string());
    }
    if launch.follow_log
        && let Ok(meta) = f.metadata()
    {
        use std::os::unix::fs::MetadataExt;
        let _ = fs::write(
            format!("{path}.offset"),
            format!("{}\n{offset}\n", meta.ino()),
        );
    }
}

/// Set the task's environment at the top of `command` (as miniwdl's
/// `cli_subprocess` backends do, since `--env` limits its length and
/// `--env-file` quotes values its own way).
pub(super) fn export_env(launch: &Launch) -> Result<(), RunError> {
    let os_error = |e: std::io::Error, path: &str| RunError::os(&e, path);
    let command_file = py::join(&launch.host_dir, "command");
    let mut command = String::new();
    for (k, v) in &launch.env {
        command.push_str(&format!("export {k}={}\n", shell_quote(v)));
    }
    command.push_str(&fs::read_to_string(&command_file).map_err(|e| os_error(e, &command_file))?);
    fs::write(&command_file, command).map_err(|e| os_error(e, &command_file))
}

/// The command a `cli_subprocess` backend's container runs: the task's
/// command, with what it prints going to `stdout.txt` and `stderr.txt`.
pub(super) fn container_command(launch: &Launch) -> [String; 3] {
    [
        "/bin/sh".into(),
        "-c".into(),
        format!(
            "{} ../command >> ../stdout.txt 2>> ../stderr.txt",
            launch.command_shell
        ),
    ]
}

/// Get an attempt ready to run in `singularity exec`: export the task's
/// environment at the top of `command`, make a scratch directory for `/tmp`
/// and `/var/tmp`, and log the invocation (miniwdl's `_run_invocation`). Returns
/// the command line, which runs the task's command, and the scratch directory,
/// for the caller to delete once it has run.
pub(super) fn exec_command(
    exe: &[String],
    run_options: &[String],
    launch: &Launch,
    reporter: &Reporter,
) -> Result<(Vec<String>, String), RunError> {
    let os_error = |e: std::io::Error, path: &str| RunError::os(&e, path);
    export_env(launch)?;

    // a scratch directory for /tmp and /var/tmp, which Singularity would
    // otherwise keep in memory, with a size limit
    let tmpdir = make_temp_dir(&launch.host_dir, "_singularity_tmpdir_")
        .map_err(|e| os_error(e, &launch.host_dir))?;
    match exec_command_in(exe, run_options, launch, &tmpdir, reporter) {
        Ok(argv) => Ok((argv, tmpdir)),
        Err(e) => {
            let _ = fs::remove_dir_all(&tmpdir);
            Err(e)
        }
    }
}

fn exec_command_in(
    exe: &[String],
    run_options: &[String],
    launch: &Launch,
    tmpdir: &str,
    reporter: &Reporter,
) -> Result<Vec<String>, RunError> {
    let mut mounts = launch.mounts.clone();
    for (container, name) in [("/tmp", "tmp"), ("/var/tmp", "var_tmp")] {
        let host_path = py::join(tmpdir, name);
        fs::create_dir(&host_path).map_err(|e| RunError::os(&e, &host_path))?;
        mounts.push(Mount {
            container_path: container.into(),
            host_path,
            writable: true,
        });
    }
    let (mut argv, binds) = invocation(exe, run_options, launch, &mounts)?;
    argv.push(launch.image.clone());
    reporter.log(
        Level::Info,
        msg!(
            "singularity invocation",
            args = argv
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" "),
            binds = mounts.len(),
            tmpdir = tmpdir
        ),
    );
    let image = argv.pop().expect("image");
    argv.extend(binds);
    argv.push(image);
    argv.extend(container_command(launch));
    Ok(argv)
}

fn run(
    exe: &[String],
    run_options: &[String],
    launch: &Launch,
    reporter: &Reporter,
    handle: &Handle,
) -> AttemptEnd {
    let (argv, tmpdir) = match exec_command(exe, run_options, launch, reporter) {
        Ok(c) => c,
        Err(e) => return AttemptEnd::Failed(e),
    };
    let end = run_exec(
        &argv,
        launch,
        reporter,
        handle,
        "singularity",
        Measure::Rusage,
    );
    let _ = fs::remove_dir_all(&tmpdir);
    end
}

/// How [`run_exec`] measures what the command used.
pub(super) enum Measure {
    /// With `wait4`, since the command runs in our process tree.
    Rusage,
    /// From what the container's [`usage::probe`] writes to file descriptor 3,
    /// which goes to this file.
    Probe(String),
    None,
}

/// Run a container's command line in the task's run directory, with what it
/// prints going to `<cli_name>.log.txt` and the task's log, returning how it
/// ended.
pub(super) fn run_exec(
    argv: &[String],
    launch: &Launch,
    reporter: &Reporter,
    handle: &Handle,
    cli_name: &'static str,
    measure: Measure,
) -> AttemptEnd {
    let log_path = py::join(&launch.host_dir, &format!("{cli_name}.log.txt"));
    let log = match fs::File::create(&log_path) {
        Ok(f) => f,
        Err(e) => {
            return AttemptEnd::Failed(RunError::os(&e, &log_path));
        }
    };
    let log2 = match log.try_clone() {
        Ok(f) => f,
        Err(e) => {
            return AttemptEnd::Failed(RunError::os_without_path(&e));
        }
    };
    if handle.cancelled() {
        return AttemptEnd::Failed(RunError::terminated(true));
    }
    let mut cmd = command(argv);
    cmd.current_dir(&launch.host_dir)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log2)
        .process_group(0);
    super::with_original_limits(&mut cmd);
    // the container's probe writes to file descriptor 3
    let probe_file = match &measure {
        // (in the shared temporary directory: only if nothing is there)
        Measure::Probe(path) => crate::runtime::fs::create_private(path).ok(),
        _ => None,
    };
    if let Some(f) = &probe_file {
        let fd = f.as_raw_fd();
        // SAFETY: dup2 and fcntl are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let spawned = cmd.spawn();
    drop(probe_file);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            // (as Python's subprocess says it)
            return AttemptEnd::Failed(RunError::os(&e, &argv[0]));
        }
    };
    let pid = child.id() as i32;
    if !handle.set_target(Target::Process(pid)) {
        kill_group(pid, libc::SIGTERM);
    }
    reporter.log(
        Level::Notice,
        msg!(format!("{cli_name} run"), pid = pid, log = log_path.clone()),
    );
    reporter.running();
    // what it prints, logged every second (as miniwdl does) and at the end
    let mut offset = 0;
    let started = Instant::now();
    let mut last_tail = started;
    let waited = wait_group(&mut child, handle, || {
        if last_tail.elapsed() >= Duration::from_secs(1) {
            last_tail = Instant::now();
            tail(&log_path, &mut offset, reporter, cli_name, launch);
        }
    });
    tail(&log_path, &mut offset, reporter, cli_name, launch);
    match waited {
        // (as Python reports a process that a signal ended)
        Ok((status, ru)) => {
            let wall = started.elapsed().as_secs_f64();
            match &measure {
                Measure::Rusage => reporter.usage(Usage::from_rusage(&ru, wall)),
                Measure::Probe(path) => {
                    let text = fs::read_to_string(path).unwrap_or_default();
                    let _ = fs::remove_file(path);
                    reporter.usage(usage::parse_probe(&text, wall));
                }
                Measure::None => {}
            }
            AttemptEnd::Exited(
                status
                    .code()
                    .map(i64::from)
                    .or_else(|| status.signal().map(|s| -i64::from(s)))
                    .unwrap_or(-1),
            )
        }
        Err(e) => AttemptEnd::Failed(RunError::os_without_path(&e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            cpu: 1,
            memory_reservation: 0,
            memory_limit: 0,
            image: "/cache/docker___ubuntu_22.04.sif".into(),
            mounts: Vec::new(),
            user: None,
            groups: Vec::new(),
            network: None,
            privileged: false,
            verbose: false,
            follow_log: false,
            chown: false,
            return_codes: None,
            runtime: Default::default(),
        }
    }

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn image_paths() {
        assert_eq!(
            image_path("/cache", "quay.io/biocontainers/samtools:1.9--h91753b0_8"),
            (
                "/cache/docker___quay.io_biocontainers_samtools_1.9--h91753b0_8.sif".into(),
                "docker://quay.io/biocontainers/samtools:1.9--h91753b0_8".into()
            )
        );
    }

    #[test]
    fn invocations() {
        let mounts = vec![
            Mount {
                container_path: "/mnt/miniwdl_task_container/work".into(),
                host_path: "/runs/call-t/work".into(),
                writable: true,
            },
            Mount {
                container_path: "/mnt/miniwdl_task_container/work/_miniwdl_inputs/0/a.txt".into(),
                host_path: "/data/a.txt".into(),
                writable: false,
            },
        ];
        let mut l = launch();
        let (args, binds) = invocation(
            &strings(&["singularity"]),
            &strings(&["--containall"]),
            &l,
            &mounts,
        )
        .unwrap();
        assert_eq!(
            args,
            strings(&[
                "singularity",
                "exec",
                "--pwd",
                "/mnt/miniwdl_task_container/work",
                "--containall"
            ])
        );
        assert_eq!(
            binds,
            strings(&[
                "--bind",
                "/runs/call-t/work:/mnt/miniwdl_task_container/work",
                "--bind",
                "/data/a.txt:/mnt/miniwdl_task_container/work/_miniwdl_inputs/0/a.txt:ro",
            ])
        );

        l.verbose = true;
        l.privileged = true;
        let (args, _) = invocation(&strings(&["apptainer", "-q"]), &[], &l, &[]).unwrap();
        assert_eq!(
            args,
            strings(&[
                "apptainer",
                "-q",
                "--verbose",
                "exec",
                "--pwd",
                "/mnt/miniwdl_task_container/work",
                "--add-caps",
                "all"
            ])
        );

        let colon = Mount {
            container_path: "/mnt/x".into(),
            host_path: "/data/a:b".into(),
            writable: false,
        };
        let e = invocation(&strings(&["singularity"]), &[], &l, &[colon]).unwrap_err();
        assert_eq!(e.class_name(), "InputError");
    }

    #[test]
    fn output_lines() {
        assert_eq!(lines(b"\n  a\nb  \n"), strings(&["a", "b"]));
        assert_eq!(lines(b""), strings(&[""]));
    }
}
