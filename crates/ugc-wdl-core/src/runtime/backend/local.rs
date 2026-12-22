//! Running task commands directly on this host, without containers: the
//! command runs in the task's working directory with the host's environment,
//! and paths inside the task are host paths.

use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use super::usage::Usage;
use super::{Backend, Handle, Isolation, Launch, Reporter, Target, host_resources, shell_quote};
use crate::msg;
use crate::runtime::container::HostLimits;
use crate::runtime::error::RunError;
use crate::runtime::log::Level;
use crate::runtime::signals;
use crate::runtime::task::AttemptEnd;

pub struct Local {
    limits: HostLimits,
}

impl Local {
    pub fn new() -> Local {
        Local {
            limits: host_resources(),
        }
    }
}

impl Default for Local {
    fn default() -> Self {
        Local::new()
    }
}

/// Send `signal` to a process group.
pub fn kill_group(pgid: i32, signal: i32) {
    if pgid > 0 {
        // SAFETY: kill has no memory-safety preconditions.
        unsafe {
            libc::kill(-pgid, signal);
        }
    }
}

/// How long a cancelled command has to finish after its SIGTERM.
const GRACE: Duration = Duration::from_secs(10);

/// Whether any process is left in a process group.
fn group_exists(pgid: i32) -> bool {
    // SAFETY: kill has no memory-safety preconditions (signal 0 only checks).
    pgid > 0
        && (unsafe { libc::kill(-pgid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

impl Backend for Local {
    fn host_limits(&self) -> HostLimits {
        self.limits
    }

    fn isolation(&self) -> Isolation {
        Isolation::None
    }

    fn prepare_image(&self, image: &str, reporter: Reporter) {
        reporter.image(Ok(image.to_string()));
    }

    fn start(&self, launch: Launch, reporter: Reporter) -> Handle {
        let handle = Handle::default();
        let h = handle.clone();
        std::thread::spawn(move || {
            let end = run(&launch, &reporter, &h);
            reporter.exited(end);
        });
        handle
    }
}

fn run(launch: &Launch, reporter: &Reporter, handle: &Handle) -> AttemptEnd {
    let script = format!(
        "{} {} >> {} 2>> {}",
        launch.command_shell,
        shell_quote(&format!("{}/command", launch.host_dir)),
        shell_quote(&launch.host_stdout),
        shell_quote(&launch.host_stderr)
    );
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(&script)
        .current_dir(&launch.host_work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    super::with_original_limits(&mut cmd);
    for (k, v) in &launch.env {
        cmd.env(k, v);
    }
    if handle.cancelled() {
        return AttemptEnd::Failed(RunError::terminated(true));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return AttemptEnd::Failed(RunError::os(&e, "/bin/sh"));
        }
    };
    let pid = child.id() as i32;
    if !handle.set_target(Target::Process(pid)) {
        kill_group(pid, libc::SIGTERM);
    }
    reporter.log(Level::Notice, msg!("local run", pid = pid as i64));
    reporter.running();
    let started = Instant::now();
    match wait_group(&mut child, handle, || {}) {
        Ok((status, ru)) => {
            reporter.usage(Usage::from_rusage(&ru, started.elapsed().as_secs_f64()));
            use std::os::unix::process::ExitStatusExt;
            let code = status
                .code()
                .map(i64::from)
                .or_else(|| status.signal().map(|s| 128 + i64::from(s)))
                .unwrap_or(-1);
            reporter.log(Level::Notice, msg!("local exit", exit_code = code));
            AttemptEnd::Exited(code)
        }
        Err(e) => AttemptEnd::Failed(RunError::os_without_path(&e)),
    }
}

/// Wait for a child that leads its own process group, calling `poll` every so
/// often. Once `handle` is cancelled (which sends the group SIGTERM), the group
/// gets SIGKILL if it hasn't finished 10 seconds later (or at once, on a second
/// signal), and so does what it started if that outlives it. Returns its exit status
/// and what it and the descendants it waited for used.
pub(super) fn wait_group(
    child: &mut Child,
    handle: &Handle,
    mut poll: impl FnMut(),
) -> std::io::Result<(ExitStatus, libc::rusage)> {
    use std::os::unix::process::ExitStatusExt;
    let pid = child.id() as i32;
    let mut killed_at: Option<Instant> = None;
    // checked often at first, so that short commands finish promptly, then
    // every 50 ms
    let mut pause = Duration::from_millis(1);
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: an all-zero rusage is valid.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: status and ru are valid for writing. (std's Child isn't
        // asked about the process afterwards.)
        let rc = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut ru) };
        if rc == pid {
            // On a cancel the command's shell goes at once, but what it
            // started may take the SIGTERM in its stride: the rest of the
            // group gets what's left of its time, then SIGKILL too.
            if handle.cancelled() {
                let since = killed_at.unwrap_or_else(Instant::now);
                while group_exists(pid) {
                    if since.elapsed() > GRACE || signals::repeated() {
                        kill_group(pid, libc::SIGKILL);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            return Ok((ExitStatus::from_raw(status), ru));
        }
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        poll();
        if handle.cancelled() {
            match killed_at {
                None => killed_at = Some(Instant::now()),
                // (a second signal: whoever sent it isn't waiting)
                Some(t) if t.elapsed() > GRACE || signals::repeated() => {
                    kill_group(pid, libc::SIGKILL);
                }
                Some(_) => {}
            }
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}
