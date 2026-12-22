//! The call cache (miniwdl's `WDL.runtime.cache`, its `dir` backend): the
//! outputs of each task or workflow call that succeeded, stored as JSON under
//! `[call_cache] dir` by a key from the callee's digest and the call's inputs, to
//! be reused by later calls with the same key. An entry is only reused while the
//! files and directories its inputs and outputs refer to are older than it.
//!
//! The keys and entries are miniwdl's, so ugc-wdl and miniwdl can share a
//! cache directory.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::time::SystemTime;

use ugc_wdl_lang::digest::{base32_lower, sha256};
use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;
use ugc_wdl_lang::types::Type;
use ugc_wdl_lang::value::Value;

use super::download::urlparse;
use super::error::{Class, RunError};
use super::fs::{at, exists, is_dir, is_file, rmtree_atomic, touch_lock_file, walk, write_atomic};
use super::glob::fnmatchcase;
use super::log::Logger;
use super::settings::Settings;
use super::stdlib::downloadable;
use super::values::{rewrite_env_paths, sort_keys, values_to_json};
use crate::msg;

/// The version of the entry format, which is part of the key.
pub const CALL_CACHE_VERSION: i64 = 2;

/// The key of a call to the task or workflow `name` with this `digest`:
/// `name/digest/inputs_digest`, the entry's path under the cache directory.
pub fn call_cache_key(name: &str, digest: &str, inputs: &Env) -> Result<String, RunError> {
    Ok(format!("{name}/{digest}/{}", digest_inputs(inputs)?))
}

/// miniwdl's `digest_inputs`: a digest of the inputs as sorted, compact JSON with
/// the entry format version.
pub fn digest_inputs(inputs: &Env) -> Result<String, RunError> {
    let key_json = Json::Object(vec![
        (
            "miniwdlCallCacheVersion".into(),
            Json::Int(CALL_CACHE_VERSION),
        ),
        ("inputs".into(), values_to_json(inputs, "")?),
    ]);
    let text = sort_keys(&key_json).dumps_compact();
    Ok(base32_lower(&sha256(text.as_bytes())[..20]))
}

/// Local paths an entry depends on besides its inputs and outputs (miniwdl's
/// `CallCacheAddPaths`): WDL 1.2 paths relative to the source file, which an
/// entry is only reused while they're unchanged, or still missing. Directories
/// end with `/`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AddPaths {
    pub present: BTreeSet<String>,
    pub absent: BTreeSet<String>,
}

impl AddPaths {
    pub fn add(&mut self, path: String, absent: bool) {
        if absent {
            self.absent.insert(path);
        } else {
            self.present.insert(path);
        }
    }

    pub fn update(&mut self, other: &AddPaths) {
        self.present.extend(other.present.iter().cloned());
        self.absent.extend(other.absent.iter().cloned());
    }
}

pub struct CallCache {
    get: bool,
    put: bool,
    dir: String,
    logger: Logger,
    downloads: DownloadSettings,
    /// Local copies of URIs downloaded in this run (files, then directories),
    /// whether or not they went into the download cache.
    memo: RefCell<[HashMap<String, String>; 2]>,
    /// Shared flocks on the download cache entries this run uses, held while it
    /// lasts.
    flocks: FlockHolder,
    /// The additional paths of the entries found or stored in this run, by key.
    entry_add_paths: RefCell<HashMap<String, AddPaths>>,
}

/// `[download_cache]`.
#[derive(Debug, Clone, Default)]
struct DownloadSettings {
    get: bool,
    put: bool,
    dir: String,
    ignore_query: bool,
    enable_patterns: Vec<String>,
    disable_patterns: Vec<String>,
    flock: bool,
}

impl CallCache {
    /// The cache for a run, logging as `CallCache` under `logger`. Creates the
    /// cache directory if outputs are to be stored.
    pub fn new(settings: &Settings, logger: &Logger) -> Result<CallCache, RunError> {
        if settings.download_cache_put {
            let dir = &settings.download_cache_dir;
            let flock = py::join(dir, "_miniwdl_flock");
            fs::create_dir_all(dir)
                .and_then(|()| touch_lock_file(&flock))
                .map_err(|e| RunError::os(&e, &flock))?;
        }
        if settings.call_cache_put {
            fs::create_dir_all(&settings.call_cache_dir)
                .map_err(|e| RunError::os(&e, &settings.call_cache_dir))?;
        }
        Ok(CallCache {
            get: settings.call_cache_get,
            put: settings.call_cache_put,
            dir: settings.call_cache_dir.clone(),
            logger: logger.child("CallCache"),
            downloads: DownloadSettings {
                get: settings.download_cache_get,
                put: settings.download_cache_put,
                dir: settings.download_cache_dir.clone(),
                ignore_query: settings.download_cache_ignore_query,
                enable_patterns: settings.download_cache_enable_patterns.clone(),
                disable_patterns: settings.download_cache_disable_patterns.clone(),
                flock: settings.download_cache_flock,
            },
            memo: RefCell::default(),
            flocks: FlockHolder::default(),
            entry_add_paths: RefCell::default(),
        })
    }

    /// A cache that's off, for tests.
    #[cfg(test)]
    pub fn disabled(logger: &Logger) -> CallCache {
        CallCache {
            get: false,
            put: false,
            dir: String::new(),
            logger: logger.child("CallCache"),
            downloads: DownloadSettings::default(),
            memo: RefCell::default(),
            flocks: FlockHolder::default(),
            entry_add_paths: RefCell::default(),
        }
    }

    fn entry_path(&self, key: &str) -> String {
        py::join(&self.dir, &format!("{key}.json"))
    }

    /// The outputs stored for `key`, if there's an entry and the files and
    /// directories it refers to haven't changed since; otherwise `None`, after
    /// deleting an entry that's out of date.
    pub fn get(&self, key: &str, inputs: &Env, output_types: &[(String, Type)]) -> Option<Env> {
        if !self.get {
            return None;
        }
        let file_path = self.entry_path(key);
        let (run_dir, add_paths, cached) = match read_entry(&file_path, output_types) {
            Ok(entry) => entry,
            Err(Unreadable::Missing) => {
                self.logger
                    .info(msg!("call cache miss", cache_file = file_path));
                return None;
            }
            Err(Unreadable::Error(error)) => {
                self.logger.warning(msg!(
                    "call cache entry present, but unreadable",
                    cache_file = file_path,
                    error = error
                ));
                return None;
            }
        };
        self.logger.notice(msg!(
            "call cache hit",
            run_dir = run_dir.unwrap_or_else(|| "?".into()),
            cache_file = file_path
        ));
        if self.files_coherent(&file_path, inputs)
            && self.files_coherent(&file_path, &cached)
            && self.add_paths_coherent(&file_path, &add_paths)
        {
            self.entry_add_paths
                .borrow_mut()
                .insert(key.to_string(), add_paths);
            return Some(cached);
        }
        if let Err(e) = fs::remove_file(&file_path) {
            self.logger.warning(msg!(
                "unable to delete invalidated cache entry",
                cache_file = file_path,
                error = py::os_error(&e, &file_path)
            ));
        }
        None
    }

    /// Store the outputs of a call that succeeded in `run_dir`, which depended
    /// on `add_paths` besides its inputs and outputs.
    pub fn put(
        &self,
        key: &str,
        outputs: &Env,
        run_dir: &str,
        inputs: &Env,
        add_paths: &AddPaths,
    ) -> Result<(), RunError> {
        if self.put {
            self.put_entry(key, outputs, run_dir, inputs, add_paths)?;
        }
        self.entry_add_paths
            .borrow_mut()
            .insert(key.to_string(), add_paths.clone());
        Ok(())
    }

    /// The additional paths of an entry found or stored in this run (miniwdl's
    /// `get_add_paths`), for the workflow that made the call.
    pub fn get_add_paths(&self, key: &str) -> AddPaths {
        self.entry_add_paths
            .borrow()
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    fn put_entry(
        &self,
        key: &str,
        outputs: &Env,
        run_dir: &str,
        inputs: &Env,
        add_paths: &AddPaths,
    ) -> Result<(), RunError> {
        let strings = |paths: &BTreeSet<String>| {
            Json::Array(paths.iter().map(|p| Json::Str(p.clone())).collect())
        };
        let mut envelope = vec![
            (
                "miniwdlCallCacheVersion".to_string(),
                Json::Int(CALL_CACHE_VERSION),
            ),
            ("inputs".into(), values_to_json(inputs, "")?),
            ("outputs".into(), values_to_json(outputs, "")?),
            ("additionalPaths".into(), strings(&add_paths.present)),
            ("absentPaths".into(), strings(&add_paths.absent)),
        ];
        if !run_dir.is_empty() {
            envelope.push(("dir".into(), Json::Str(run_dir.to_string())));
        }
        let filename = self.entry_path(key);
        let io = |e: std::io::Error, path: &str| RunError::os(&e, path);
        let parent = py::dirname(&filename);
        fs::create_dir_all(parent).map_err(|e| io(e, parent))?;
        write_atomic(&Json::Object(envelope).dumps(Some(2)), &filename, "\n")
            .map_err(|e| io(e, &filename))?;
        self.logger
            .info(msg!("call cache insert", cache_file = filename));
        Ok(())
    }

    /// For a file a workflow's `write_*()` wrote: the path of an identical file
    /// written before, if the cache has one, or else this one, after storing it
    /// (keyed by its contents). This keeps the inputs of the calls it's passed to
    /// the same from run to run, so that they can be reused.
    pub fn written_file(&self, filename: &str, run_dir: &str) -> Result<String, RunError> {
        let contents = fs::read(filename).map_err(|e| RunError::os(&e, filename))?;
        let hex: String = sha256(&contents)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let inputs: Env =
            Bindings::new().bind("file_sha256".to_string(), Value::string(hex.as_str()));
        let key = format!("write_/{}", digest_inputs(&inputs)?);
        let types = vec![("file".to_string(), Type::file())];
        if let Some(cached) = self.get(&key, &inputs, &types) {
            let v = cached.resolve("file").expect("checked by get");
            return Ok(v.as_str().unwrap_or_default().to_string());
        }
        let file = Value::file(filename)
            .map_err(|e| RunError::new(Class::Other("ValueError"), e.message))?;
        let outputs: Env = Bindings::new().bind("file".to_string(), file);
        self.put(&key, &outputs, run_dir, &inputs, &AddPaths::default())?;
        Ok(filename.to_string())
    }

    /// miniwdl's `_check_files_coherence`: whether every local file and directory
    /// among the values exists and is no newer than the entry.
    fn files_coherent(&self, cache_file: &str, values: &Env) -> bool {
        let Ok(cutoff) = effective_mtime(cache_file) else {
            return false;
        };
        let mut changed: Option<String> = None;
        let _ = rewrite_env_paths(values, &mut |path, directory| {
            if changed.is_none()
                && !downloadable(path, directory)
                && !matches!(path_mtime_after(path, cutoff, directory), Ok(false))
            {
                changed = Some(path.to_string());
            }
            Ok(Some(path.to_string()))
        });
        match changed {
            None => true,
            Some(path) => {
                self.logger.warning(msg!(
                    "cache entry invalid due to deleted or modified file/directory",
                    cache_file = cache_file,
                    changed = path
                ));
                false
            }
        }
    }

    /// miniwdl's `_check_add_paths_coherence`.
    fn add_paths_coherent(&self, cache_file: &str, add_paths: &AddPaths) -> bool {
        let Ok(cutoff) = effective_mtime(cache_file) else {
            return false;
        };
        for path in &add_paths.present {
            let isdir = path.ends_with('/');
            let stripped = match path.trim_end_matches('/') {
                "" => "/",
                p => p,
            };
            let kind_ok =
                fs::metadata(stripped).is_ok_and(|m| if isdir { m.is_dir() } else { m.is_file() });
            if !kind_ok || !matches!(path_mtime_after(stripped, cutoff, isdir), Ok(false)) {
                self.logger.warning(msg!(
                    "cache entry invalid due to deleted or modified additional path",
                    cache_file = cache_file,
                    changed = path.clone()
                ));
                return false;
            }
        }
        for path in &add_paths.absent {
            let stripped = match path.trim_end_matches('/') {
                "" => "/",
                p => p,
            };
            if fs::metadata(stripped).is_ok() {
                self.logger.warning(msg!(
                    "cache entry invalid due to created additional path",
                    cache_file = cache_file,
                    changed = path.clone()
                ));
                return false;
            }
        }
        true
    }
}

enum Unreadable {
    Missing,
    Error(String),
}

/// The download cache (the rest of miniwdl's `CallCache`): input files and
/// directories downloaded from URIs, kept under `[download_cache] dir` at paths
/// made from the URIs, to be used by later runs instead of downloading again.
impl CallCache {
    /// Where the download of `uri` goes in the cache, or `None` if it can't be
    /// cached (miniwdl's `download_path`).
    pub fn download_path(&self, uri: &str, directory: bool) -> Option<String> {
        let s = &self.downloads;
        let parts = urlparse(uri.trim_end_matches('/'));
        if parts.scheme.is_empty()
            || parts.netloc.is_empty()
            || !(s.ignore_query
                || (parts.params.is_empty() && parts.query.is_empty() && parts.fragment.is_empty()))
        {
            return None;
        }
        let uri = format!("{}://{}{}", parts.scheme, parts.netloc, parts.path);
        let enable: &[String] = if s.enable_patterns.is_empty() {
            &["*".to_string()]
        } else {
            &s.enable_patterns
        };
        if !enable.iter().any(|p| fnmatchcase(&uri, p))
            || s.disable_patterns.iter().any(|p| fnmatchcase(&uri, p))
        {
            return None;
        }
        let (dn, fname) = match parts.path.rfind('/') {
            Some(i) => {
                let head = &parts.path[..=i];
                let trimmed = head.trim_end_matches('/');
                (
                    if trimmed.is_empty() { head } else { trimmed },
                    &parts.path[i + 1..],
                )
            }
            None => ("", parts.path.as_str()),
        };
        if fname.is_empty() {
            return None;
        }
        // the same nesting depth for every entry (which miniwdl's
        // clean_download_cache.sh assumes)
        let dn = format!(
            "_{}",
            dn.trim_matches('/').replace('_', "__").replace('/', "_")
        );
        let mut p = py::join(&s.dir, if directory { "dirs" } else { "files" });
        for part in [parts.scheme.as_str(), &parts.netloc, &dn, fname] {
            p = py::join(&p, part);
        }
        Some(p)
    }

    /// The local copy of `uri` downloaded earlier in this run, or found in the
    /// download cache (then holding a shared flock on it for the rest of the
    /// run).
    pub fn get_download(
        &self,
        uri: &str,
        directory: bool,
        logger: Option<&Logger>,
    ) -> Option<String> {
        let uri = if directory {
            uri.trim_end_matches('/')
        } else {
            uri
        };
        if let Some(p) = self.memo.borrow()[directory as usize].get(uri) {
            return Some(p.clone());
        }
        let logger = logger.map_or_else(|| self.logger.clone(), |l| l.child("CallCache"));
        let p = self.download_path(uri, directory);
        let found = p
            .as_deref()
            .is_some_and(|p| self.downloads.get && if directory { is_dir(p) } else { is_file(p) });
        let p = match (found, p) {
            (true, Some(p)) => p,
            (_, p) => {
                logger.debug(msg!(
                    "no download cache hit",
                    uri = uri,
                    cache_path = p.map_or(Json::Null, Json::Str)
                ));
                return None;
            }
        };
        let flocked = if self.downloads.flock {
            self.flock(&self.flocks, &p, false, false, directory)
        } else {
            Ok(())
        };
        match flocked {
            Ok(()) => {
                logger.info(msg!("found in download cache", uri = uri, cache_path = p));
                Some(p)
            }
            Err(e) => {
                logger.warning(msg!(
                    "found in download cache, but unable to flock",
                    uri = uri,
                    cache_path = p,
                    exception = py::os_error_without_path(&e)
                ));
                None
            }
        }
    }

    /// Move a finished download of `uri` into the cache and return its new
    /// path, or if it can't be cached, remember it for this run and return it
    /// as it is.
    pub fn put_download(
        &self,
        uri: &str,
        filename: &str,
        directory: bool,
        logger: Option<&Logger>,
    ) -> Result<String, RunError> {
        let uri = if directory {
            uri.trim_end_matches('/')
        } else {
            uri
        };
        let logger = logger.map_or_else(|| self.logger.clone(), |l| l.child("CallCache"));
        let Some(p) = self.download_cacheable(uri, directory) else {
            self.memo_download(uri, filename, directory);
            return Ok(filename.to_string());
        };
        let mut moved = false;
        {
            // a transient exclusive flock on the whole cache (adding and removing
            // entries one at a time)
            let transient = FlockHolder::default();
            let all = py::join(&self.downloads.dir, "_miniwdl_flock");
            self.flock(&transient, &all, true, true, false)
                .map_err(at(&all))?;
            if !exists(&p) {
                // atomic, as the download ran under the cache directory
                renames(filename, &p).map_err(|e| RunError::os_from_to(&e, filename, &p))?;
                moved = true;
                logger.info(msg!("stored in download cache", uri = uri, cache_path = p));
            }
            if self.downloads.flock {
                self.flock(&self.flocks, &p, false, false, directory)
                    .map_err(at(&p))?;
            }
        }
        if !moved {
            // an identical download that finished first is in the cache: drop
            // this one rather than keep two
            logger.warning(msg!(
                "discarding completed download colliding with a new cache entry",
                uri = uri,
                downloaded = filename,
                cache_path = p
            ));
            if directory {
                rmtree_atomic(filename).map_err(at(filename))?;
            } else {
                match fs::remove_file(filename) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        return Err(RunError::os(&e, filename));
                    }
                    _ => {}
                }
            }
        }
        self.memo_download(uri, &p, directory);
        Ok(p)
    }

    /// Where a download of `uri` would go in the cache, if downloads are kept.
    pub fn download_cacheable(&self, uri: &str, directory: bool) -> Option<String> {
        if !self.downloads.put {
            return None;
        }
        self.download_path(uri, directory)
    }

    /// Remember for the rest of the run that `filename` is a local copy of
    /// `uri`.
    pub fn memo_download(&self, uri: &str, filename: &str, directory: bool) {
        self.memo.borrow_mut()[directory as usize]
            .entry(uri.to_string())
            .or_insert_with(|| filename.to_string());
    }

    /// The download cache directory.
    pub fn download_dir(&self) -> &str {
        &self.downloads.dir
    }

    /// Take an advisory lock on a file, or for a directory on the file next to
    /// it named `<name>._miniwdl_flock`, held by `holder`, and update its access
    /// time.
    fn flock(
        &self,
        holder: &FlockHolder,
        filename: &str,
        exclusive: bool,
        wait: bool,
        directory: bool,
    ) -> io::Result<()> {
        let mut flockname = filename.to_string();
        if directory {
            // not every file system can flock directories
            flockname = py::join(
                py::dirname(filename),
                &format!("{}._miniwdl_flock", py::basename(filename)),
            );
            touch_lock_file(&flockname)?;
        }
        holder.flock(&flockname, exclusive, wait)?;
        bump_atime(filename)
    }
}

/// Advisory locks (flocks) on files, held until this is dropped (miniwdl's
/// `FlockHolder`).
#[derive(Default)]
pub struct FlockHolder {
    flocks: RefCell<HashMap<String, (fs::File, bool)>>,
}

impl FlockHolder {
    /// Open `filename` and lock it, shared or `exclusive`, waiting for the lock
    /// if `wait`.
    pub fn flock(&self, filename: &str, exclusive: bool, wait: bool) -> io::Result<()> {
        loop {
            let real = py::realpath(filename).to_string_lossy().into_owned();
            if !exclusive && self.flocks.borrow().contains_key(&real) {
                return Ok(());
            }
            let file = fs::OpenOptions::new()
                .read(true)
                .write(exclusive)
                .open(&real)?;
            let mut op = if exclusive {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            };
            if !wait {
                op |= libc::LOCK_NB;
            }
            // SAFETY: flock on a file descriptor this owns.
            if unsafe { libc::flock(file.as_raw_fd(), op) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // the name may have been replaced between the open and the lock
            let (by_fd, by_name) = (file.metadata()?, fs::metadata(&real)?);
            if by_fd.dev() == by_name.dev() && by_fd.ino() == by_name.ino() {
                self.flocks.borrow_mut().insert(real, (file, exclusive));
                return Ok(());
            }
        }
    }
}

/// Set a file's access time to now, keeping its modification time (miniwdl's
/// `bump_atime`).
fn bump_atime(filename: &str) -> io::Result<()> {
    let file = fs::File::open(py::realpath(filename))?;
    file.set_times(fs::FileTimes::new().set_accessed(SystemTime::now()))
}

/// Python's `os.renames`: make the new path's parent directories, rename, then
/// delete the old path's parent directories that are left empty.
fn renames(old: &str, new: &str) -> io::Result<()> {
    let head = py::dirname(new);
    if !head.is_empty() && !py::basename(new).is_empty() && !exists(head) {
        fs::create_dir_all(head)?;
    }
    fs::rename(old, new)?;
    let mut head = py::dirname(old).to_string();
    if !head.is_empty() && !py::basename(old).is_empty() {
        // os.removedirs
        while !head.is_empty() && fs::remove_dir(&head).is_ok() {
            let parent = py::dirname(&head).to_string();
            if parent == head {
                break;
            }
            head = parent;
        }
    }
    Ok(())
}

/// Read an entry: the run directory that made it, its additional paths, and the
/// outputs, typed by `output_types`.
fn read_entry(
    file_path: &str,
    output_types: &[(String, Type)],
) -> Result<(Option<String>, AddPaths, Env), Unreadable> {
    let bytes = match fs::read(file_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Unreadable::Missing),
        Err(e) => return Err(Unreadable::Error(py::os_error(&e, file_path))),
    };
    let text = String::from_utf8(bytes).map_err(|e| Unreadable::Error(e.to_string()))?;
    let envelope = match Json::loads(&text).map_err(Unreadable::Error)? {
        Json::Object(members) => members,
        _ => return Err(Unreadable::Error("not a JSON object".into())),
    };
    let member = |name: &str| envelope.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    // can't differ, since the version is part of the key
    if member("miniwdlCallCacheVersion") != Some(&Json::Int(CALL_CACHE_VERSION)) {
        return Err(Unreadable::Error(String::new()));
    }
    let run_dir = match member("dir") {
        Some(Json::Str(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let strings = |name: &str| -> Result<BTreeSet<String>, Unreadable> {
        match member(name) {
            None => Ok(BTreeSet::new()),
            Some(Json::Array(items)) => items
                .iter()
                .map(|j| match j {
                    Json::Str(s) => Ok(s.clone()),
                    _ => Err(Unreadable::Error(format!("{name}: expected strings"))),
                })
                .collect(),
            Some(_) => Err(Unreadable::Error(format!("{name}: expected an array"))),
        }
    };
    let add_paths = AddPaths {
        present: strings("additionalPaths")?,
        absent: strings("absentPaths")?,
    };
    let Some(Json::Object(outputs)) = member("outputs") else {
        return Err(Unreadable::Error("'outputs'".into()));
    };
    let mut cached: Env = Bindings::new();
    for (key, j) in outputs {
        if key.starts_with('#') {
            continue;
        }
        let Some((_, ty)) = output_types.iter().find(|(n, _)| n == key) else {
            return Err(Unreadable::Error(format!("unknown input/output: {key}")));
        };
        let v = Value::from_json(ty, j)
            .map_err(|e| Unreadable::Error(format!("{} (in {key})", e.message)))?;
        cached = cached.bind(key.clone(), v);
    }
    if let Some((name, _)) = output_types.iter().find(|(n, _)| !cached.has_binding(n)) {
        return Err(Unreadable::Error(format!("missing output: {name}")));
    }
    Ok((run_dir, add_paths, cached))
}

/// The later of a path's own modification time and, for a link, its target's,
/// in nanoseconds.
fn effective_mtime(path: impl AsRef<std::path::Path>) -> std::io::Result<i128> {
    let ns = |m: fs::Metadata| i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let own = ns(fs::symlink_metadata(&path)?);
    let target = ns(fs::metadata(&path)?);
    Ok(own.max(target))
}

/// Whether the path, or for a directory anything in it, was modified after
/// `cutoff`.
fn path_mtime_after(path: &str, cutoff: i128, directory: bool) -> std::io::Result<bool> {
    if effective_mtime(path)? > cutoff {
        return Ok(true);
    }
    if directory {
        for entry in walk(path).map_err(|(e, _)| e)? {
            for inside in entry.dir_paths().chain(entry.file_paths()) {
                if effective_mtime(&inside)? > cutoff {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_matches_miniwdl() {
        // miniwdl: WDL.runtime.cache.digest_inputs(WDL.Env.Bindings()
        //     .bind("s", WDL.Value.String("ü")).bind("n", WDL.Value.Int(1)))
        let inputs: Env = Bindings::new()
            .bind("s".to_string(), Value::string("ü"))
            .bind("n".to_string(), Value::int(1));
        assert_eq!(
            digest_inputs(&inputs).unwrap(),
            "tn3oovsh2kzsqfetk2tbk7kex4w6bbdn"
        );
    }
}
