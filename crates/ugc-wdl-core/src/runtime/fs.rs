//! File system helpers with the semantics of miniwdl's `WDL._util`: atomic writes,
//! forced links, run directory provisioning and permission changes.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ugc_wdl_lang::py;

/// A name part unique to this process and moment, for temporary files (miniwdl
/// uses `uuid1()`).
pub fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}-{}-{n}", std::process::id())
}

/// Write `contents` followed by `end` to a temporary file, then rename it over
/// `filename` (miniwdl's `write_atomic`).
pub fn write_atomic(contents: &str, filename: &str, end: &str) -> io::Result<()> {
    let tmp = format!("{filename}.tmp.{}", unique_suffix());
    fs::write(&tmp, format!("{contents}{end}"))?;
    fs::rename(&tmp, filename)
}

/// An error from the system with the path it's about, which Python's has and
/// Rust's doesn't.
pub type PathError = (io::Error, String);

/// For `map_err`: the error with the path it's about.
pub fn at(path: &str) -> impl FnOnce(io::Error) -> PathError + '_ {
    move |e| (e, path.to_string())
}

/// As [`at`], for a path as the system has it (shown as text in the error).
pub fn at_path(path: &Path) -> impl FnOnce(io::Error) -> PathError + use<> {
    let path = path.to_string_lossy().into_owned();
    move |e| (e, path)
}

/// Point a symbolic link named `dst` at `src`, atomically replacing any link
/// already there.
pub fn symlink_force(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<()> {
    let tmp = beside(dst.as_ref());
    std::os::unix::fs::symlink(src, &tmp)?;
    fs::rename(&tmp, dst)
}

/// A name of its own next to `path`, to make something under before it takes
/// `path`'s place.
fn beside(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", unique_suffix()));
    PathBuf::from(tmp)
}

/// Make `dst` a hard link to `src`, atomically replacing any link already there.
pub fn link_force(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<()> {
    let tmp = beside(dst.as_ref());
    fs::hard_link(src, &tmp)?;
    fs::rename(&tmp, dst)
}

/// Make `dst` a hard link to `src`, or, where that can't be because they're
/// on different file systems, a symbolic link: returns whether it's the
/// symbolic one. (miniwdl fails there, with "Invalid cross-device link".)
pub fn link_or_symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<bool> {
    match link_force(&src, &dst) {
        Ok(()) => Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => symlink_force(src, dst).map(|()| true),
        Err(e) => Err(e),
    }
}

/// Make a new directory in `dir` named `prefix` and 8 random characters, for
/// only this user (Python's `tempfile.mkdtemp`).
pub fn make_temp_dir(dir: &str, prefix: &str) -> io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::DirBuilderExt;
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let mut urandom = fs::File::open("/dev/urandom")?;
    loop {
        let mut bytes = [0u8; 8];
        urandom.read_exact(&mut bytes)?;
        let name: String = bytes
            .iter()
            .map(|b| CHARS[*b as usize % CHARS.len()] as char)
            .collect();
        let path = py::join(dir, &format!("{prefix}{name}"));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The directory for temporary files (Python's `tempfile.gettempdir`): the
/// first of `$TMPDIR`, `$TEMP`, `$TMP`, `/tmp`, `/var/tmp`, `/usr/tmp` and the
/// working directory where a file can be made.
pub fn gettempdir() -> String {
    static DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let mut candidates: Vec<String> = ["TMPDIR", "TEMP", "TMP"]
            .iter()
            .filter_map(|v| std::env::var(v).ok().filter(|d| !d.is_empty()))
            .collect();
        candidates.extend(["/tmp", "/var/tmp", "/usr/tmp"].map(String::from));
        candidates.push(py::getcwd());
        for dir in candidates {
            let dir = py::abspath(&dir);
            let probe = py::join(&dir, &format!(".ugc_probe_{}", unique_suffix()));
            let made = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .is_ok();
            if made {
                let _ = fs::remove_file(&probe);
                return dir;
            }
        }
        "/tmp".to_string()
    })
    .clone()
}

/// Delete a directory tree (or a file) after renaming it, so that a partly
/// deleted tree is never left at its original path.
pub fn rmtree_atomic(path: &str) -> io::Result<()> {
    let path = py::abspath(path);
    let tmp = py::join(
        py::dirname(&path),
        &format!(".rmtree_atomic.{}", unique_suffix()),
    );
    fs::rename(&path, &tmp)?;
    if is_dir(&tmp) {
        fs::remove_dir_all(&tmp)
    } else {
        fs::remove_file(&tmp)
    }
}

pub fn exists(path: &str) -> bool {
    fs::metadata(path).is_ok()
}

pub fn lexists(path: &str) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn is_file(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

pub fn is_dir(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

pub fn is_link(path: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// One directory visited by [`walk`]: its path, and the names of the
/// subdirectories and other entries in it, as they are (a file's name needn't
/// be UTF-8).
#[derive(Debug)]
pub struct WalkEntry {
    pub root: PathBuf,
    pub dirs: Vec<OsString>,
    pub files: Vec<OsString>,
}

impl WalkEntry {
    /// The paths of the entries that aren't directories.
    pub fn file_paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.files.iter().map(|name| self.root.join(name))
    }

    /// The paths of the subdirectories.
    pub fn dir_paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.dirs.iter().map(|name| self.root.join(name))
    }
}

/// Python's `os.walk(path, followlinks=False)`, top down: links to directories
/// are listed as directories but not entered, and everything else that isn't a
/// directory (including broken links) is listed as a file. A directory that
/// can't be read is an error, with its path (as miniwdl has `os.walk` raise).
pub fn walk(path: &str) -> Result<Vec<WalkEntry>, PathError> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::from(path)];
    while let Some(root) = stack.pop() {
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let entries: io::Result<Vec<_>> = fs::read_dir(&root).and_then(Iterator::collect);
        let entries = match entries {
            Ok(entries) => entries,
            Err(e) => return Err((e, root.to_string_lossy().into_owned())),
        };
        for entry in entries {
            if entry.path().is_dir() {
                dirs.push(entry.file_name());
            } else {
                files.push(entry.file_name());
            }
        }
        dirs.sort();
        files.sort();
        for d in dirs.iter().rev() {
            let full = root.join(d);
            if !full.is_symlink() {
                stack.push(full);
            }
        }
        out.push(WalkEntry { root, dirs, files });
    }
    Ok(out)
}

/// miniwdl's `path_really_within` for a path that exists: after resolving
/// links, whether it's `dir` or inside it.
pub fn really_within(path: &Path, dir: &str) -> bool {
    path.canonicalize()
        .is_ok_and(|real| real.starts_with(py::realpath(dir)))
}

/// Add permission bits recursively, without following links (miniwdl's
/// `chmod_R_plus`). The files are taken by the names they have, which needn't
/// be UTF-8: a task's command can leave any file in its directory.
/// An error comes with the path it's about.
pub fn chmod_r_plus(path: &str, file_bits: u32, dir_bits: u32) -> Result<(), PathError> {
    let about = |p: &std::path::Path| {
        let p = p.to_string_lossy().into_owned();
        move |e: io::Error| (e, p)
    };
    let add = |p: &std::path::Path, bits: u32| -> Result<(), PathError> {
        let mode = fs::metadata(p).map_err(about(p))?.permissions().mode() & 0o7777;
        fs::set_permissions(p, fs::Permissions::from_mode(mode | bits)).map_err(about(p))
    };
    if !is_dir(path) {
        return if is_link(path) {
            Ok(())
        } else {
            add(path.as_ref(), file_bits)
        };
    }
    if !is_link(path) {
        add(path.as_ref(), dir_bits)?;
    }
    let mut stack = vec![std::path::PathBuf::from(path)];
    while let Some(dir) = stack.pop() {
        let entries: io::Result<Vec<_>> = fs::read_dir(&dir).and_then(Iterator::collect);
        for entry in entries.map_err(about(&dir))? {
            let p = entry.path();
            let kind = entry.file_type().map_err(about(&p))?;
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                // (first, so that it can be read)
                add(&p, dir_bits)?;
                stack.push(p);
            } else {
                add(&p, file_bits)?;
            }
        }
    }
    Ok(())
}

/// The byte size of a file, or of all the files (not links) under a directory
/// (miniwdl's `pathsize`).
pub fn pathsize(path: &str) -> io::Result<u64> {
    if !is_dir(path) {
        return Ok(fs::metadata(path)?.len());
    }
    let mut total = 0;
    for entry in walk(path).map_err(|(e, _)| e)? {
        for full in entry.file_paths() {
            if !full.is_symlink() {
                total += fs::metadata(&full)?.len();
            }
        }
    }
    Ok(total)
}

/// The time `seconds` after the epoch, for a number read from a file: one
/// that isn't a time (negative, not a number, or beyond the year 9999) is
/// taken to the nearest that is rather than panicking.
pub fn time_at(seconds: f64) -> SystemTime {
    const LAST: f64 = 253_402_300_799.0;
    let seconds = if seconds.is_nan() {
        0.0
    } else {
        seconds.clamp(0.0, LAST)
    };
    UNIX_EPOCH + Duration::from_secs_f64(seconds)
}

/// Broken-down local time.
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millis: u32,
}

impl LocalTime {
    pub fn at(t: SystemTime) -> LocalTime {
        let since = t.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
        // (as a time_t, which libc deprecates naming on musl)
        let secs = since.as_secs() as _;
        // SAFETY: localtime_r only writes the struct we pass it.
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&secs, &mut tm);
            tm
        };
        LocalTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
            millis: since.subsec_millis(),
        }
    }

    pub fn now() -> LocalTime {
        LocalTime::at(SystemTime::now())
    }

    /// `%Y%m%d_%H%M%S`, as run directories are named.
    pub fn compact(&self) -> String {
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// `%Y-%m-%d %H:%M:%S.mmm`, as log lines begin.
    pub fn log_format(&self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            self.year, self.month, self.day, self.hour, self.minute, self.second, self.millis
        )
    }
}

/// Seconds since the epoch, as a float.
pub fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Create the run directory for `name` under `parent_dir` (the working directory
/// by default), named for the current time; or, when `parent_dir` ends in `/.`,
/// use `parent_dir` itself. With `last_link`, point `_LAST` in the parent
/// directory at it (miniwdl's `provision_run_dir`).
///
/// An error comes with the path it's about, as Python's does.
pub fn provision_run_dir(
    name: &str,
    parent_dir: Option<&str>,
    last_link: bool,
) -> Result<String, PathError> {
    let here = parent_dir
        .is_some_and(|p| matches!(p, "." | "./") || p.ends_with("/.") || p.ends_with("/./"));
    let mut parent = py::abspath(parent_dir.unwrap_or(&py::getcwd()));
    let run_dir = if here {
        make_dirs(&parent)?;
        let run_dir = parent.clone();
        parent = py::dirname(&parent).to_string();
        run_dir
    } else {
        loop {
            let candidate = py::join(&parent, &format!("{}_{name}", LocalTime::now().compact()));
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(_) if !exists(&parent) => make_dirs(&parent)?,
                Err(e) => return Err((e, candidate)),
            }
        }
    };
    if last_link && run_dir != parent {
        let link = py::join(&parent, "_LAST");
        if is_link(&link) || !(here || lexists(&link)) {
            symlink_force(py::basename(&run_dir), &link).map_err(|e| (e, link))?;
        }
    }
    Ok(run_dir)
}

/// Make a directory and those above it that are missing (Python's
/// `os.makedirs(path, exist_ok=True)`). An error comes with the directory
/// that couldn't be made, which Python's names.
pub fn make_dirs(path: &str) -> Result<(), PathError> {
    let mut missing = Vec::new();
    let mut at = path.trim_end_matches('/');
    while !at.is_empty() && !exists(at) {
        missing.push(at);
        at = py::dirname(at).trim_end_matches('/');
    }
    for dir in missing.into_iter().rev() {
        match fs::create_dir(dir) {
            Ok(()) => {}
            // (made meanwhile, by another call of the same workflow)
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_dir(dir) => {}
            Err(e) => return Err((e, dir.to_string())),
        }
    }
    Ok(())
}

/// Make sure the file `path` is there, to be locked: without emptying it, and
/// without following a link (the download cache is under the shared temporary
/// directory by default, where someone else may have put one).
pub fn touch_lock_file(path: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map(drop)
}

/// A new file that only this user can read or write, which fails if anything
/// is at `path` already.
pub fn create_private(path: &str) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Lock a run's log, as miniwdl does, to show that the run is going
/// (`is_locked`). The lock lasts as long as the file returned is kept.
pub fn lock_for_run(path: &str) -> Option<fs::File> {
    use std::os::fd::AsRawFd;
    let f = fs::OpenOptions::new().append(true).open(path).ok()?;
    // SAFETY: flock on a file we own.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

/// The limit on open files this process started with, once it has been raised.
static OPEN_FILES_BEFORE: AtomicU64 = AtomicU64::new(u64::MAX);

/// Let this process have more files open than the usual 1024: a run keeps a
/// log or two open for every call and subworkflow that is going, and a lock
/// for every cached download it uses. The limit goes up to the hard limit, or
/// 65536 if that is less. Commands the tasks run get the old one back
/// (`original_open_files`).
pub fn raise_open_files() {
    const WANTED: libc::rlim_t = 65536;
    // SAFETY: the struct is valid for getrlimit to write and setrlimit to read.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return;
        }
        let before = limit.rlim_cur;
        let wanted = WANTED.min(limit.rlim_max);
        if before >= wanted {
            return;
        }
        limit.rlim_cur = wanted;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
            let _ = OPEN_FILES_BEFORE.compare_exchange(
                u64::MAX,
                before as u64,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }
}

/// The limit on open files before `raise_open_files` raised it, if it did.
pub fn original_open_files() -> Option<u64> {
    match OPEN_FILES_BEFORE.load(Ordering::SeqCst) {
        u64::MAX => None,
        before => Some(before),
    }
}

/// Whether a process holds a lock on `path` (a run's log): whether that run is
/// going.
pub fn is_locked(path: &str) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = fs::File::open(path) else {
        return false;
    };
    // SAFETY: flock on a file we own; the lock (if taken) goes with it.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("ugc-fs-test-{name}-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn files_made_where_others_can_write() {
        let dir = scratch("shared");
        let path = |name: &str| py::join(&dir, name);
        // a lock file: made if it's missing, left as it is if it's there
        touch_lock_file(&path("lock")).unwrap();
        assert_eq!(fs::read(path("lock")).unwrap(), b"");
        fs::write(path("lock"), "kept").unwrap();
        touch_lock_file(&path("lock")).unwrap();
        assert_eq!(fs::read(path("lock")).unwrap(), b"kept");
        // and never through a link someone left in its place
        fs::write(path("theirs"), "precious").unwrap();
        std::os::unix::fs::symlink(path("theirs"), path("linked")).unwrap();
        assert!(touch_lock_file(&path("linked")).is_err());
        std::os::unix::fs::symlink(path("nowhere"), path("dangling")).unwrap();
        assert!(touch_lock_file(&path("dangling")).is_err());
        assert!(!exists(&path("nowhere")));

        let f = create_private(&path("new")).unwrap();
        assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(create_private(&path("new")).is_err());
        assert!(create_private(&path("linked")).is_err());
        assert!(create_private(&path("dangling")).is_err());
        assert_eq!(fs::read(path("theirs")).unwrap(), b"precious");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn times_that_are_not_times() {
        let secs = |t: f64| time_at(t).duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert_eq!(secs(1_794_000_000.5), 1_794_000_000.5);
        assert_eq!(secs(-5.0), 0.0);
        assert_eq!(secs(f64::NAN), 0.0);
        assert_eq!(secs(1e300), 253_402_300_799.0);
        assert_eq!(secs(f64::INFINITY), 253_402_300_799.0);
        // and they can be shown
        LocalTime::at(time_at(1e300)).log_format();
    }

    #[test]
    fn chmod_adds_bits_whatever_the_names() {
        use std::os::unix::ffi::OsStrExt;
        let dir = scratch("chmod");
        let path = std::path::Path::new(&dir);
        let odd = std::ffi::OsStr::from_bytes(b"caf\xe9");
        fs::create_dir(path.join("sub")).unwrap();
        fs::create_dir(path.join("sub").join(odd)).unwrap();
        let files = [
            path.join(odd),
            path.join("sub/plain"),
            path.join("sub").join(odd).join("deep"),
        ];
        for f in &files {
            fs::write(f, "").unwrap();
            fs::set_permissions(f, fs::Permissions::from_mode(0o400)).unwrap();
        }
        fs::write(path.join("outside"), "").unwrap();
        fs::set_permissions(path.join("outside"), fs::Permissions::from_mode(0o400)).unwrap();
        std::os::unix::fs::symlink("../outside", path.join("sub/link")).unwrap();
        std::os::unix::fs::symlink("nowhere", path.join("sub/broken")).unwrap();
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        chmod_r_plus(&py::join(&dir, "sub"), 0o660, 0o770).unwrap();
        assert_eq!(mode(&path.join("sub").join(odd)) & 0o770, 0o770);
        assert_eq!(mode(&files[1]), 0o660);
        assert_eq!(mode(&files[2]), 0o660);
        // not what a link points at, nor what's beside the directory
        assert_eq!(mode(&path.join("outside")), 0o400);
        assert_eq!(mode(&files[0]), 0o400);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn errors_with_their_paths() {
        let dir = scratch("paths");
        let file = py::join(&dir, "file");
        fs::write(&file, "").unwrap();
        // what's missing, and what's in the way
        let missing = py::join(&dir, "missing");
        let (e, path) = chmod_r_plus(&missing, 0o660, 0o770).unwrap_err();
        assert_eq!(py::os_error_class(&e), "FileNotFoundError");
        assert_eq!(path, missing);
        let under = py::join(&file, "a/b");
        let (e, path) = make_dirs(&under).unwrap_err();
        assert_eq!(py::os_error_class(&e), "NotADirectoryError");
        assert_eq!(path, py::join(&file, "a"));
        let (e, path) = walk(&missing).unwrap_err();
        assert_eq!(
            super::super::error::RunError::os(&e, &path).message,
            format!("[Errno 2] No such file or directory: '{missing}'")
        );
        // a link, which is about two paths
        let e = link_force(&missing, py::join(&dir, "link")).unwrap_err();
        assert_eq!(
            super::super::error::RunError::os_from_to(&e, "/a", "/b").message,
            "[Errno 2] No such file or directory: '/a' -> '/b'"
        );
        // and through `?`
        fn through() -> Result<(), super::super::error::RunError> {
            Ok(make_dirs("/dev/null/x")?)
        }
        let e = through().unwrap_err();
        assert_eq!(e.class_name(), "NotADirectoryError");
        assert_eq!(e.message, "[Errno 20] Not a directory: '/dev/null/x'");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_dirs_and_last_link() {
        let parent = scratch("rundir");
        let a = provision_run_dir("wf", Some(&parent), true).unwrap();
        assert!(py::basename(&a).ends_with("_wf"));
        assert_eq!(
            fs::read_link(py::join(&parent, "_LAST"))
                .unwrap()
                .to_string_lossy(),
            py::basename(&a)
        );
        let here = py::join(&parent, "exact/.");
        let b = provision_run_dir("wf", Some(&here), true).unwrap();
        assert_eq!(b, py::join(&parent, "exact"));
        assert_eq!(
            fs::read_link(py::join(&parent, "_LAST"))
                .unwrap()
                .to_string_lossy(),
            "exact"
        );
        fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn atomic_writes_and_sizes() {
        let dir = scratch("write");
        let f = py::join(&dir, "a.txt");
        write_atomic("hello", &f, "\n").unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "hello\n");
        fs::create_dir(py::join(&dir, "sub")).unwrap();
        write_atomic("12345", &py::join(&dir, "sub/b"), "").unwrap();
        symlink_force("a.txt", py::join(&dir, "link")).unwrap();
        // the link isn't counted
        assert_eq!(pathsize(&dir).unwrap(), 11);
        rmtree_atomic(&py::join(&dir, "sub")).unwrap();
        assert!(!exists(&py::join(&dir, "sub")));
        fs::remove_dir_all(&dir).unwrap();
    }
}
