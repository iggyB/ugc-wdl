//! `run --tui`: the run goes on in a background process, in a session of its
//! own, and the viewer watches it. Quitting the viewer or losing the terminal
//! leaves the run going; reattach with `ugc-wdl tui`.
//!
//! The background runner writes its log (and its standard output) to a file
//! next to where the run directory will be, until the run directory exists;
//! then it moves the file into the run directory as `.ugc/runner.log` and
//! writes the run directory's path to `<log>.dir`, which the viewer waits for.

use std::fs;
use std::io::Write;

use ugc_wdl_core::runtime::fs::write_atomic;
use ugc_wdl_lang::py;

/// Set in the background runner's environment to the log file it writes to.
pub const LOG_ENV: &str = "UGC_WDL_BACKGROUND_LOG";

/// In the background runner, once the run directory exists: move the log into
/// it and tell the viewer where the run is.
pub fn hand_off(log: &str, run_dir: &str) {
    let dest = py::join(run_dir, ".ugc/runner.log");
    if fs::rename(log, &dest).is_err() {
        // (on another filesystem: copy what's there, and write the rest there)
        if let Ok(text) = fs::read(log)
            && let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&dest)
        {
            let _ = f.write_all(&text);
            use std::os::fd::AsRawFd;
            // SAFETY: dup2 onto the standard descriptors, from a file we
            // keep open by leaking it.
            unsafe {
                libc::dup2(f.as_raw_fd(), 1);
                libc::dup2(f.as_raw_fd(), 2);
            }
            std::mem::forget(f);
            let _ = fs::remove_file(log);
        }
    }
    let _ = write_atomic(run_dir, &format!("{log}.dir"), "\n");
}

#[cfg(feature = "tui")]
pub use with_tui::run_in_background;

#[cfg(feature = "tui")]
mod with_tui {
    use std::ffi::OsString;
    use std::io::{self, IsTerminal, Write};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, ExitCode, Stdio};
    use std::time::Duration;

    use ugc_wdl_lang::py;

    use super::LOG_ENV;
    use crate::cli::RunArgs;

    /// Start the run in the background and watch it.
    pub fn run_in_background(args: &RunArgs) -> ExitCode {
        if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
            eprintln!(
                "ugc-wdl run: --tui needs a terminal (run without it, or watch the run with `ugc-wdl tui` from one)"
            );
            return ExitCode::from(2);
        }
        match start(args) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("ugc-wdl run: couldn't start the run in the background: {e}");
                ExitCode::from(1)
            }
        }
    }

    fn start(args: &RunArgs) -> io::Result<ExitCode> {
        let log = py::join(
            &nearest_dir(args.dir.as_ref().map(|d| d.to_string_lossy().into_owned())),
            &format!(".ugc-wdl-{}.log", std::process::id()),
        );
        let file = std::fs::File::create(&log)?;
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args(without_tui(std::env::args_os().skip(1).collect()))
            .env(LOG_ENV, &log)
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file);
        // SAFETY: setsid is async-signal-safe; in a session of its own, the
        // runner gets no SIGHUP when the terminal goes, nor the viewer's Ctrl-C
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        // Until the viewer is up, a Ctrl-C here is all there is to stop the
        // run with: the runner is in a session of its own and wouldn't get it.
        ugc_wdl_core::runtime::signals::install();
        let mut child = cmd.spawn()?;
        let marker = format!("{log}.dir");
        let run_dir = loop {
            if let Some(signal) = ugc_wdl_core::runtime::signals::received() {
                // SAFETY: kill has no memory-safety preconditions; the child
                // hasn't been waited for, so the pid is its.
                unsafe {
                    libc::kill(child.id() as i32, libc::SIGTERM);
                }
                let _ = child.wait();
                let _ = std::fs::remove_file(&log);
                let _ = std::fs::remove_file(&marker);
                eprintln!("ugc-wdl run: stopped before the run started");
                return Ok(ExitCode::from(128 + signal as u8));
            }
            if let Ok(dir) = std::fs::read_to_string(&marker) {
                let _ = std::fs::remove_file(&marker);
                break dir.trim().to_string();
            }
            if let Some(status) = child.try_wait()? {
                // it ended before the run started (bad inputs, say): show what
                // it said, as a run in the foreground would have
                let text = std::fs::read(&log).unwrap_or_default();
                let _ = std::fs::remove_file(&log);
                if status.success() {
                    io::stdout().write_all(&text)?;
                } else {
                    io::stderr().write_all(&text)?;
                }
                return Ok(ExitCode::from(status.code().unwrap_or(1) as u8));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // (from here the viewer has the keys, and signals do as they usually do)
        ugc_wdl_core::runtime::signals::restore();
        let pid = child.id();
        let color = !(args.no_color || std::env::var_os("NO_COLOR").is_some());
        let exited = crate::tui::watch(&run_dir, color, Some(child))?;
        Ok(match exited {
            Some(status) => {
                let what = if status.success() {
                    format!("the run succeeded: {}", py::join(&run_dir, "outputs.json"))
                } else {
                    format!("the run failed: {}", py::join(&run_dir, "error.json"))
                };
                eprintln!("ugc-wdl: {what}");
                ExitCode::from(status.code().unwrap_or(1) as u8)
            }
            None => {
                eprintln!(
                    "ugc-wdl: the run carries on in the background (pid {pid}): {run_dir}\n  \
                     watch it again with: ugc-wdl tui {}\n  its log: {}",
                    shell_word(&run_dir),
                    py::join(&run_dir, ".ugc/runner.log")
                );
                ExitCode::SUCCESS
            }
        })
    }

    /// The arguments without the first `--tui` (before any `--`).
    fn without_tui(mut argv: Vec<OsString>) -> Vec<OsString> {
        let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
        if let Some(i) = argv[..end].iter().position(|a| a == "--tui") {
            argv.remove(i);
        }
        argv
    }

    /// The directory the run directory will be made in, or its nearest
    /// ancestor that exists.
    fn nearest_dir(dir: Option<String>) -> String {
        let mut d = dir.map_or_else(py::getcwd, |d| py::abspath(&d));
        while !Path::new(&d).is_dir() && d != "/" && !d.is_empty() {
            d = py::dirname(&d).to_string();
        }
        if d.is_empty() { "/".into() } else { d }
    }

    fn shell_word(s: &str) -> String {
        if s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
        {
            s.to_string()
        } else {
            format!("'{}'", s.replace('\'', r"'\''"))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn tui_comes_out_of_the_arguments() {
            let args = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
            assert_eq!(
                without_tui(args(&["w.wdl", "--tui", "x=1"])),
                args(&["w.wdl", "x=1"])
            );
            assert_eq!(
                without_tui(args(&["w.wdl", "--", "--tui"])),
                args(&["w.wdl", "--", "--tui"])
            );
        }

        #[test]
        fn the_log_goes_where_the_run_will() {
            let tmp = std::env::temp_dir().to_string_lossy().into_owned();
            let tmp = py::abspath(&tmp);
            assert_eq!(nearest_dir(Some(tmp.clone())), tmp);
            assert_eq!(nearest_dir(Some(py::join(&tmp, "no/such/dir"))), tmp);
            assert_eq!(nearest_dir(Some(py::join(&tmp, "exact/."))), tmp);
            assert_eq!(nearest_dir(None), py::getcwd());
        }
    }
}
