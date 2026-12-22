//! What an attempt of a task used, as the backend that ran it measured it: its
//! wall time, CPU time and peak memory. The driver puts it in the event stream
//! (a `usage` event), where `ugc-wdl report` and the TUI find it.
//!
//! - Commands that run as our child processes (the local backend, Singularity
//!   and Apptainer, udocker) are measured with `wait4`'s resource usage: the
//!   CPU time of the whole process tree and the largest resident set of any
//!   process in it.
//! - Docker and Podman containers aren't our children, so the container's
//!   shell reads its own cgroup's counters once the command ends ([`probe`]):
//!   `memory.peak` and `cpu.stat` (cgroup v2), or `memory.max_usage_in_bytes`
//!   and `cpuacct.usage` (v1). A cgroup's memory counts the page cache too, so
//!   a command that reads large files can show more than its resident set.
//! - Slurm jobs are looked up with `sacct` (MaxRSS, TotalCPU, ElapsedRaw),
//!   when the cluster keeps accounting.
//!
//! Any of the numbers can be missing, when there was no way to measure it.

use ugc_wdl_lang::json::Json;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub wall_seconds: Option<f64>,
    /// User plus system time.
    pub cpu_seconds: Option<f64>,
    pub peak_memory_bytes: Option<i64>,
    /// How it was measured: `rusage`, `cgroup` or `sacct` (or `slurm`, for
    /// only the job's state).
    pub source: &'static str,
    /// Whether it was killed for running out of memory (its container's
    /// cgroup limit, or its Slurm job's).
    pub out_of_memory: bool,
    /// Whether it was killed for running out of time (its Slurm job's limit).
    pub timed_out: bool,
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

impl Usage {
    /// The fields of a `usage` event.
    pub fn fields(&self) -> Vec<(String, Json)> {
        let mut out = Vec::new();
        if let Some(w) = self.wall_seconds {
            out.push(("wall_seconds".into(), Json::Float(round3(w))));
        }
        if let Some(c) = self.cpu_seconds {
            out.push(("cpu_seconds".into(), Json::Float(round3(c))));
        }
        if let Some(m) = self.peak_memory_bytes {
            out.push(("peak_memory_bytes".into(), Json::Int(m)));
        }
        out.push(("source".into(), Json::Str(self.source.into())));
        if self.out_of_memory {
            out.push(("out_of_memory".into(), Json::Bool(true)));
        }
        if self.timed_out {
            out.push(("timed_out".into(), Json::Bool(true)));
        }
        out
    }

    /// From what `wait4` says about a process tree that ran for `wall`
    /// seconds.
    pub fn from_rusage(ru: &libc::rusage, wall: f64) -> Usage {
        let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        // (kilobytes on Linux, bytes on macOS)
        // (a c_long, which is narrower on 32-bit targets)
        #[allow(clippy::useless_conversion)]
        let maxrss = i64::from(ru.ru_maxrss);
        let peak = if cfg!(target_os = "macos") {
            maxrss
        } else {
            maxrss.saturating_mul(1024)
        };
        Usage {
            wall_seconds: Some(wall),
            cpu_seconds: Some(secs(ru.ru_utime) + secs(ru.ru_stime)),
            peak_memory_bytes: (peak > 0).then_some(peak),
            source: "rusage",
            out_of_memory: false,
            timed_out: false,
        }
    }
}

/// What starts the lines [`probe`] prints.
pub const PROBE_MARK: &str = "ugc-usage";

/// Shell commands, to run in a container after the task's command, that print
/// the container's cgroup counters (each line of each file that exists,
/// prefixed with [`PROBE_MARK`] and the file's path) to `out` (such as `>&3`,
/// or nothing for standard output). Only shell builtins, so they work in any
/// image that has a shell.
pub fn probe(out: &str) -> String {
    format!(
        "for f in /sys/fs/cgroup/memory.peak /sys/fs/cgroup/cpu.stat /sys/fs/cgroup/memory.events \
         /sys/fs/cgroup/memory/memory.max_usage_in_bytes /sys/fs/cgroup/cpuacct/cpuacct.usage \
         /sys/fs/cgroup/memory/memory.oom_control; \
         do if [ -r \"$f\" ]; then while read -r l; do echo \"{PROBE_MARK} $f $l\"; done < \"$f\"; fi; \
         done{}",
        if out.is_empty() {
            String::new()
        } else {
            format!(" {out}")
        }
    )
}

/// `sh -c` text that runs `command` and then [`probe`], exiting as `command`
/// did.
pub fn with_probe(command: &str, out: &str) -> String {
    format!(
        "{command}; ugc_rc=$?; {{ {}; }} 2>/dev/null; exit $ugc_rc",
        probe(out)
    )
}

/// The usage in what [`probe`] printed (among other lines), for a container
/// that ran for `wall` seconds.
pub fn parse_probe(text: &str, wall: f64) -> Usage {
    let mut usage = Usage {
        wall_seconds: Some(wall),
        source: "cgroup",
        ..Usage::default()
    };
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix(PROBE_MARK) else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let (Some(file), Some(first)) = (words.next(), words.next()) else {
            continue;
        };
        let second = words.next();
        let num = |s: &str| s.parse::<i64>().ok();
        match (file.rsplit('/').next().unwrap_or(""), second) {
            ("memory.peak" | "memory.max_usage_in_bytes", None) => {
                if let Some(n) = num(first) {
                    usage.peak_memory_bytes = Some(n);
                }
            }
            ("cpu.stat", Some(v)) if first == "usage_usec" => {
                if let Some(n) = num(v) {
                    usage.cpu_seconds = Some(n as f64 / 1e6);
                }
            }
            // (a process killed for memory, though the shell lived on)
            ("memory.events" | "memory.oom_control", Some(v)) if first == "oom_kill" => {
                if num(v).is_some_and(|n| n > 0) {
                    usage.out_of_memory = true;
                }
            }
            ("cpuacct.usage", None) if usage.cpu_seconds.is_none() => {
                if let Some(n) = num(first) {
                    usage.cpu_seconds = Some(n as f64 / 1e9);
                }
            }
            _ => {}
        }
    }
    usage
}

/// The lines of `text` that aren't [`probe`]'s.
pub fn without_probe(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|l| !l.trim_start().starts_with(PROBE_MARK))
        .collect()
}

/// A Slurm memory size such as `10240K` or `1.50G` (powers of 1024), in bytes.
fn slurm_bytes(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, unit) = match s.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => (&s[..i], c.to_ascii_uppercase()),
        _ => (s, 'B'),
    };
    let mult: f64 = match unit {
        'B' => 1.0,
        'K' => 1024.0,
        'M' => 1024.0f64.powi(2),
        'G' => 1024.0f64.powi(3),
        'T' => 1024.0f64.powi(4),
        'P' => 1024.0f64.powi(5),
        _ => return None,
    };
    num.parse::<f64>().ok().map(|n| (n * mult).round() as i64)
}

/// A Slurm duration, `[DD-[HH:]]MM:SS[.mmm]`, in seconds.
fn slurm_seconds(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().ok()?, r),
        None => (0.0, s),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let mut secs = 0.0;
    for p in &parts {
        secs = secs * 60.0 + p.parse::<f64>().ok()?;
    }
    if parts.len() > 3 {
        return None;
    }
    Some(days * 86400.0 + secs)
}

/// The usage of job `id` in `sacct --noheader --parsable2
/// --format=JobIDRaw,MaxRSS,TotalCPU,ElapsedRaw` output: the job's total CPU
/// time (or its steps', added up) and elapsed time, and the largest MaxRSS of
/// its steps.
pub fn parse_sacct(text: &str, id: &str) -> Option<Usage> {
    let mut usage = Usage {
        source: "sacct",
        ..Usage::default()
    };
    let mut found = false;
    let mut steps_cpu: Option<f64> = None;
    for line in text.lines() {
        let f: Vec<&str> = line.split('|').collect();
        if f.len() < 4 {
            continue;
        }
        let job = f[0].trim();
        let (base, step) = match job.split_once('.') {
            Some((b, s)) => (b, Some(s)),
            None => (job, None),
        };
        if base != id {
            continue;
        }
        found = true;
        if let Some(m) = slurm_bytes(f[1]) {
            usage.peak_memory_bytes = Some(usage.peak_memory_bytes.map_or(m, |p| p.max(m)));
        }
        if step.is_none() {
            usage.cpu_seconds = slurm_seconds(f[2]);
            usage.wall_seconds = f[3].trim().parse::<f64>().ok();
        } else if let Some(c) = slurm_seconds(f[2]) {
            steps_cpu = Some(steps_cpu.unwrap_or(0.0) + c);
        }
    }
    // (the job's line has its steps' total, unless that's missing)
    if usage.cpu_seconds.is_none_or(|c| c == 0.0) && steps_cpu.is_some() {
        usage.cpu_seconds = steps_cpu;
    }
    found.then_some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_output() {
        let text = "hello\n\
            ugc-usage /sys/fs/cgroup/memory.peak 52428800\n\
            ugc-usage /sys/fs/cgroup/cpu.stat usage_usec 1500000\n\
            ugc-usage /sys/fs/cgroup/cpu.stat user_usec 1000000\n";
        assert_eq!(
            parse_probe(text, 2.0),
            Usage {
                wall_seconds: Some(2.0),
                cpu_seconds: Some(1.5),
                peak_memory_bytes: Some(52428800),
                source: "cgroup",
                out_of_memory: false,
                timed_out: false,
            }
        );
        let killed = "ugc-usage /sys/fs/cgroup/memory.events oom 1\n\
            ugc-usage /sys/fs/cgroup/memory.events oom_kill 1\n";
        assert!(parse_probe(killed, 1.0).out_of_memory);
        let v1 = "ugc-usage /sys/fs/cgroup/memory/memory.oom_control under_oom 0\n\
            ugc-usage /sys/fs/cgroup/memory/memory.oom_control oom_kill 0\n";
        assert!(!parse_probe(v1, 1.0).out_of_memory);
        let v1 = "ugc-usage /sys/fs/cgroup/memory/memory.max_usage_in_bytes 1024\n\
            ugc-usage /sys/fs/cgroup/cpuacct/cpuacct.usage 2500000000\n";
        let u = parse_probe(v1, 1.0);
        assert_eq!(u.cpu_seconds, Some(2.5));
        assert_eq!(u.peak_memory_bytes, Some(1024));
        assert_eq!(without_probe(text), "hello\n");
    }

    #[test]
    fn probe_runs_in_sh() {
        let script = with_probe("exit 3", "");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        // whatever this host's cgroups are, only probe lines come out
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.lines().all(|l| l.starts_with(PROBE_MARK)), "{text}");
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn sacct_output() {
        let text = "41|||12\n\
            41.batch|10240K|00:01.500|12\n\
            41.extern|0||12\n\
            42|1.5G|1-00:00:02|90000\n\
            43|||0\n";
        assert_eq!(
            parse_sacct(text, "41"),
            Some(Usage {
                wall_seconds: Some(12.0),
                cpu_seconds: Some(1.5),
                peak_memory_bytes: Some(10240 * 1024),
                source: "sacct",
                out_of_memory: false,
                timed_out: false,
            })
        );
        let u = parse_sacct(text, "42").unwrap();
        assert_eq!(u.peak_memory_bytes, Some(1610612736));
        assert_eq!(u.cpu_seconds, Some(86402.0));
        assert_eq!(parse_sacct(text, "44"), None);
        assert_eq!(slurm_seconds("01:02:03.5"), Some(3723.5));
        assert_eq!(slurm_seconds("02:03"), Some(123.0));
    }
}
