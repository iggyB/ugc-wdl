//! A task's file work that can take long: copying its inputs, deleting its
//! temporary and working directories, linking the files of its Directory
//! outputs, and opening up the permissions of all that its command left. Each runs on a thread of its own and reports back as a command does,
//! so that meanwhile the driver goes on starting and finishing other tasks and
//! following signals and requests.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ugc_wdl_lang::py;

use super::backend::Reporter;
use super::container::delete_artifacts;
use super::error::{Class, RunError};
use super::fs::{PathError, at_path, chmod_r_plus, link_or_symlink, make_dirs, rmtree_atomic};
use super::log::{Level, Msg};
use crate::msg;

/// Ends a copy before its next file.
#[derive(Debug, Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn check(&self) -> Result<(), Failed> {
        if self.0.load(Ordering::Relaxed) {
            return Err(Failed::Stopped);
        }
        Ok(())
    }
}

/// Why a copy didn't finish, as miniwdl has it from Python's `shutil`.
enum Failed {
    /// An error from the system, and the file it's about if that's known
    /// (an `OSError`, or its subclass for the error).
    Os(io::Error, Option<String>),
    /// A file that can't be copied (`shutil.SpecialFileError`).
    Special(String),
    /// The files of a directory that couldn't be copied, after copying the
    /// others (`shutil.Error`): each one's path, where its copy was to go,
    /// and what went wrong.
    Files(Vec<(String, String, String)>),
    Stopped,
}

impl Failed {
    fn at(path: &Path) -> impl FnOnce(io::Error) -> Failed {
        let path = path.to_string_lossy().into_owned();
        move |e| Failed::Os(e, Some(path))
    }

    /// Python's `str()` of the exception.
    fn message(&self) -> String {
        match self {
            Failed::Os(e, Some(path)) => py::os_error(e, path),
            Failed::Os(e, None) => py::os_error_without_path(e),
            Failed::Special(message) => message.clone(),
            Failed::Files(files) => {
                let files: Vec<String> = files
                    .iter()
                    .map(|(from, to, why)| {
                        format!("({}, {}, {})", py::repr(from), py::repr(to), py::repr(why))
                    })
                    .collect();
                format!("[{}]", files.join(", "))
            }
            Failed::Stopped => String::new(),
        }
    }

    fn into_error(self) -> RunError {
        let class = match &self {
            Failed::Os(e, _) => py::os_error_class(e),
            Failed::Special(_) => "SpecialFileError",
            Failed::Files(_) => "Error",
            Failed::Stopped => return RunError::terminated(true),
        };
        RunError::new(Class::Other(class), self.message())
    }
}

/// Make the copies of a task's inputs (see `Container::input_copies`), then
/// send `Report::Copied`.
pub fn copy_inputs(copies: Vec<(String, String)>, stop: Stop, reporter: Reporter) {
    std::thread::spawn(move || {
        let copy_all = || -> Result<(), Failed> {
            for (host_path, copy) in &copies {
                stop.check()?;
                reporter.log(
                    Level::Info,
                    msg!("copy host input file", input = host_path, copy = copy),
                );
                make_dirs(py::dirname(copy)).map_err(|(e, dir)| Failed::Os(e, Some(dir)))?;
                if host_path.ends_with('/') {
                    let host_path = host_path.trim_end_matches('/');
                    copy_tree(Path::new(host_path), Path::new(copy), &stop)?;
                } else {
                    copy_file(Path::new(host_path), Path::new(copy))?;
                }
            }
            Ok(())
        };
        reporter.copied(copy_all().map_err(Failed::into_error));
    });
}

/// Copy a file's contents and permissions (Python's `shutil.copy`). An error
/// names the one of the two files it's about.
fn copy_file(src: &Path, dst: &Path) -> Result<(), Failed> {
    if fs::metadata(src).is_ok_and(|m| m.file_type().is_fifo()) {
        return Err(Failed::Special(format!(
            "`{}` is a named pipe",
            src.display()
        )));
    }
    let mut from = fs::File::open(src).map_err(Failed::at(src))?;
    let mode = from
        .metadata()
        .map_err(Failed::at(src))?
        .permissions()
        .mode()
        & 0o7777;
    let mut to = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(dst)
        .map_err(Failed::at(dst))?;
    io::copy(&mut from, &mut to).map_err(|e| Failed::Os(e, None))?;
    // (whatever the umask left out)
    to.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(Failed::at(dst))
}

/// Give `dst` the permissions and the times of `src` (the part of Python's
/// `shutil.copystat` that a command can tell: which of two files is the
/// newer, as of an index and what it indexes).
fn copy_stat(src: &Path, dst: &Path) -> Result<(), Failed> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(src).map_err(Failed::at(src))?;
    fs::set_permissions(dst, fs::Permissions::from_mode(meta.mode() & 0o7777))
        .map_err(Failed::at(dst))?;
    let path = std::ffi::CString::new(dst.as_os_str().as_bytes())
        .map_err(|e| Failed::at(dst)(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let times = [
        libc::timespec {
            tv_sec: meta.atime() as _,
            tv_nsec: meta.atime_nsec() as _,
        },
        libc::timespec {
            tv_sec: meta.mtime() as _,
            tv_nsec: meta.mtime_nsec() as _,
        },
    ];
    // SAFETY: the path is a C string and `times` has the two entries
    // utimensat reads.
    if unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) } != 0 {
        return Err(Failed::at(dst)(io::Error::last_os_error()));
    }
    Ok(())
}

/// Copy a directory and all in it (Python's `shutil.copytree`), into a
/// directory that exists: what can't be copied is left for the end, as one
/// error for them all. The files are taken by the names they have, which
/// needn't be UTF-8, and they and the directories keep their times (a single
/// file, copied as by `shutil.copy`, doesn't).
fn copy_tree(src: &Path, dst: &Path, stop: &Stop) -> Result<(), Failed> {
    let entries: Vec<_> = fs::read_dir(src)
        .and_then(Iterator::collect::<io::Result<_>>)
        .map_err(Failed::at(src))?;
    match fs::create_dir(dst) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists || !dst.is_dir() => {
            return Err(Failed::at(dst)(e));
        }
        _ => {}
    }
    let mut failed = Vec::new();
    for entry in entries {
        stop.check()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let copied = if from.is_dir() {
            copy_tree(&from, &to, stop)
        } else {
            copy_file(&from, &to).and_then(|()| copy_stat(&from, &to))
        };
        match copied {
            Ok(()) => {}
            Err(Failed::Stopped) => return Err(Failed::Stopped),
            Err(Failed::Files(more)) => failed.extend(more),
            Err(e) => failed.push((
                from.to_string_lossy().into_owned(),
                to.to_string_lossy().into_owned(),
                e.message(),
            )),
        }
    }
    // (last, so that making what's in it doesn't change its time again)
    if let Err(e) = copy_stat(src, dst) {
        failed.push((
            src.to_string_lossy().into_owned(),
            dst.to_string_lossy().into_owned(),
            e.message(),
        ));
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Failed::Files(failed))
    }
}

/// A task's file work between its steps, in the order it's done. Whatever
/// isn't asked for is left out.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Chores {
    /// The task's temporary directory, to delete after its command (without
    /// a word if that fails).
    pub remove: Option<String>,
    /// Directory outputs to link file by file (`[file_io] output_hardlinks`):
    /// each directory, and where its links go.
    pub link_trees: Vec<(String, String)>,
    /// What `[file_io] delete_work` has deleted (see
    /// `Container::work_artifacts`).
    pub delete: Option<Vec<String>>,
    /// The run directory of a task that succeeded, to let the user's group
    /// into.
    pub open_up: Option<String>,
}

impl Chores {
    pub fn is_empty(&self) -> bool {
        self.remove.is_none()
            && self.link_trees.is_empty()
            && self.delete.is_none()
            && self.open_up.is_none()
    }
}

/// Do a task's chores, then send `Report::Tidied`: with an error if an output
/// couldn't be linked or the run directory opened up, which fails the task.
pub fn tidy(chores: Chores, reporter: Reporter) {
    std::thread::spawn(move || {
        if let Some(tmp) = &chores.remove {
            let _ = rmtree_atomic(tmp);
        }
        match link_trees(&chores.link_trees) {
            Ok(elsewhere) => {
                for (tree, files) in chores.link_trees.iter().zip(elsewhere) {
                    if let Some(m) = on_another_file_system(tree, files) {
                        reporter.log(Level::Warning, m);
                    }
                }
            }
            Err(e) => {
                reporter.tidied(Err(e));
                return;
            }
        }
        if let Some(paths) = chores.delete {
            match delete_artifacts(paths) {
                Ok(deleted) if deleted.is_empty() => {}
                Ok(deleted) => reporter.log(
                    Level::Info,
                    msg!("deleted task work artifacts", artifacts = deleted),
                ),
                Err(e) => reporter.log(
                    Level::Error,
                    msg!("delete_work also failed", exception = e.to_string()),
                ),
            }
        }
        let opened = match &chores.open_up {
            Some(run_dir) => chmod_r_plus(run_dir, 0o660, 0o770).map_err(RunError::from),
            None => Ok(()),
        };
        reporter.tidied(opened);
    });
}

/// Link Directory outputs file by file: each directory, and where its links
/// go (a directory that isn't there yet, in one that is). Returns, for each,
/// how many of its files are on another file system, and so linked
/// symbolically (see [`on_another_file_system`]).
pub fn link_trees(trees: &[(String, String)]) -> Result<Vec<usize>, RunError> {
    let mut elsewhere = Vec::new();
    for (from, to) in trees {
        let mut files = 0;
        link_tree(Path::new(from), Path::new(to), &mut files)?;
        elsewhere.push(files);
    }
    Ok(elsewhere)
}

/// The warning for a Directory output with `files` of its files linked
/// symbolically, if any.
pub fn on_another_file_system(tree: &(String, String), files: usize) -> Option<Msg> {
    (files > 0).then(|| {
        msg!(
            "output on another file system: symlinked instead of hardlinked",
            target = tree.0,
            link = tree.1,
            files = files as i64
        )
    })
}

/// `shutil.copytree(src, dst, symlinks=True, copy_function=link_force)`. The
/// files are taken by the names they have, which needn't be UTF-8.
fn link_tree(src: &Path, dst: &Path, elsewhere: &mut usize) -> Result<(), PathError> {
    let entries: io::Result<Vec<_>> = fs::read_dir(src).and_then(Iterator::collect);
    let entries = entries.map_err(at_path(src))?;
    match fs::create_dir(dst) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists || !dst.is_dir() => {
            return Err(at_path(dst)(e));
        }
        _ => {}
    }
    for entry in entries {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from).map_err(at_path(&from))?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&from).map_err(at_path(&from))?;
            std::os::unix::fs::symlink(target, &to).map_err(at_path(&to))?;
        } else if meta.is_dir() {
            link_tree(&from, &to, elsewhere)?;
        } else if link_or_symlink(&from, &to).map_err(at_path(&from))? {
            *elsewhere += 1;
        }
    }
    Ok(())
}
