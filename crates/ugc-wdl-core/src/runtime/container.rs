//! A task's container, as miniwdl's `TaskContainer` describes it: the run
//! directory on the host, where input files appear inside the container, how
//! paths map back to the host, and the processed `runtime {}` values.
//!
//! With the local backend there is no container: the command runs in the host
//! working directory, and input files are used where they are.

use std::collections::{BTreeMap, HashMap};
use std::fs;

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py::{self, path_really_within};
use ugc_wdl_lang::types::Type;
use ugc_wdl_lang::value::{Data, Value};

use super::error::{RunError, SourcePos};
use super::fs::{PathError, at, exists, is_dir, is_file, make_dirs, rmtree_atomic};
use super::log::{Logger, ToJson};
use super::settings::Settings;
use super::values::parse_byte_size;
use crate::msg;

/// Where the run directory appears inside containers.
pub const CONTAINER_DIR: &str = "/mnt/miniwdl_task_container";

/// A bind mount: `(container path, host path, writable)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub container_path: String,
    pub host_path: String,
    pub writable: bool,
}

/// The CPUs and memory any one task can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLimits {
    pub cpu: i64,
    pub mem_bytes: i64,
}

/// `runtime.returnCodes`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReturnCodes {
    Any,
    One(i64),
    List(Vec<i64>),
}

/// The validated runtime settings of a task (miniwdl's
/// `TaskContainer.runtime_values`).
#[derive(Debug, Clone, Default)]
pub struct RuntimeValues {
    pub inline_dockerfile: Option<String>,
    pub docker: Option<String>,
    pub docker_network: Option<String>,
    pub privileged: Option<bool>,
    pub cpu: Option<i64>,
    pub memory_reservation: Option<i64>,
    pub memory_limit: Option<i64>,
    pub max_retries: Option<i64>,
    pub preemptible: Option<i64>,
    pub return_codes: Option<ReturnCodes>,
    pub gpu: Option<bool>,
    /// The miniwdl-slurm plugin's keys, for the Slurm backends: `time_minutes`
    /// and so on.
    pub slurm: SlurmRuntime,
    /// Environment variables for the command, in order.
    pub env: Vec<(String, String)>,
}

/// The runtime keys the miniwdl-slurm plugin reads.
#[derive(Debug, Clone, Default)]
pub struct SlurmRuntime {
    pub time_minutes: Option<i64>,
    pub account: Option<String>,
    pub account_gpu: Option<String>,
    pub partition: Option<String>,
    pub partition_gpu: Option<String>,
    pub gpu_count: Option<i64>,
    pub gpu_type: Option<String>,
    pub constraint: Option<String>,
}

impl RuntimeValues {
    /// The values as miniwdl logs them, in the order it sets them.
    pub fn log_fields(&self) -> Vec<(String, Json)> {
        let mut out: Vec<(String, Json)> = Vec::new();
        let mut put = |k: &str, v: Json| out.push((k.to_string(), v));
        if let Some(v) = &self.inline_dockerfile {
            put("inlineDockerfile", v.to_json());
        }
        if let Some(v) = &self.docker {
            put("docker", v.to_json());
        }
        if let Some(v) = &self.docker_network {
            put("docker_network", v.to_json());
        }
        if let Some(v) = self.privileged {
            put("privileged", v.to_json());
        }
        if let Some(v) = self.cpu {
            put("cpu", v.to_json());
        }
        if let Some(v) = self.memory_reservation {
            put("memory_reservation", v.to_json());
        }
        if let Some(v) = self.memory_limit {
            put("memory_limit", v.to_json());
        }
        if let Some(v) = self.max_retries {
            put("maxRetries", v.to_json());
        }
        if let Some(v) = self.preemptible {
            put("preemptible", v.to_json());
        }
        if let Some(v) = &self.return_codes {
            put(
                "returnCodes",
                match v {
                    ReturnCodes::Any => Json::Str("*".into()),
                    ReturnCodes::One(i) => Json::Int(*i),
                    ReturnCodes::List(l) => l.to_json(),
                },
            );
        }
        if let Some(v) = self.gpu {
            put("gpu", v.to_json());
        }
        let slurm = &self.slurm;
        if let Some(v) = slurm.time_minutes {
            put("time_minutes", v.to_json());
        }
        for (k, v) in [
            ("slurm_account", &slurm.account),
            ("slurm_account_gpu", &slurm.account_gpu),
            ("slurm_partition", &slurm.partition),
            ("slurm_partition_gpu", &slurm.partition_gpu),
        ] {
            if let Some(v) = v {
                put(k, v.to_json());
            }
        }
        if let Some(v) = slurm.gpu_count {
            put("gpuCount", v.to_json());
        }
        if let Some(v) = &slurm.gpu_type {
            put("gpuType", v.to_json());
        }
        if let Some(v) = &slurm.constraint {
            put("slurm_constraint", v.to_json());
        }
        out
    }

    /// Set the value miniwdl calls `key` (as in [`RuntimeValues::log_fields`])
    /// from a task hook's answer; `null` takes it away. Only what decides how
    /// and where the task runs can be set this way.
    pub fn set(&mut self, key: &str, value: &Json) -> Result<(), String> {
        let int = |least: i64| match value {
            Json::Null => Ok(None),
            Json::Int(n) if *n >= least => Ok(Some(*n)),
            _ => Err(format!("{key} should be an integer of at least {least}")),
        };
        let text = || match value {
            Json::Null => Ok(None),
            Json::Str(s) if !s.is_empty() => Ok(Some(s.clone())),
            _ => Err(format!("{key} should be a string that isn't empty")),
        };
        match key {
            "cpu" => self.cpu = int(1)?,
            "memory_reservation" => self.memory_reservation = int(0)?,
            "memory_limit" => self.memory_limit = int(0)?,
            "maxRetries" => self.max_retries = int(0)?,
            "preemptible" => self.preemptible = int(0)?,
            "docker" => self.docker = text()?,
            "time_minutes" => self.slurm.time_minutes = int(1)?,
            "slurm_account" => self.slurm.account = text()?,
            "slurm_account_gpu" => self.slurm.account_gpu = text()?,
            "slurm_partition" => self.slurm.partition = text()?,
            "slurm_partition_gpu" => self.slurm.partition_gpu = text()?,
            "slurm_constraint" => self.slurm.constraint = text()?,
            "gpuCount" => self.slurm.gpu_count = int(0)?,
            "gpuType" => self.slurm.gpu_type = text()?,
            _ => return Err(format!("{key} isn't a runtime value that can be changed")),
        }
        Ok(())
    }

    /// Whether a key is among the processed values (after `env` has been added).
    pub fn contains(&self, key: &str) -> bool {
        key == "env" || self.log_fields().iter().any(|(k, _)| k == key)
    }
}

/// A task's container.
#[derive(Debug)]
pub struct Container {
    pub run_id: String,
    /// The task's run directory.
    pub host_dir: String,
    /// Where the run directory appears to the command.
    pub container_dir: String,
    /// Whether the command runs on the host, with host paths (the local backend).
    pub local: bool,
    /// Host paths of inputs to the paths the command sees; directories end with
    /// `/`. In the order added.
    pub input_path_map: Vec<(String, String)>,
    input_path_map_rev: HashMap<String, String>,
    /// 1 on the first attempt, then 2, ...
    pub try_counter: u32,
    pub runtime: RuntimeValues,
    /// Whether to bind-mount inputs (rather than copying them in).
    pub bind_input_files: bool,
    pub last_exit_code: Option<i64>,
}

impl Container {
    pub fn new(run_id: &str, host_dir: &str, local: bool) -> Result<Container, PathError> {
        let c = Container::unprovisioned(run_id, host_dir, local);
        make_dirs(&c.host_work_dir())?;
        Ok(c)
    }

    /// A container whose working directory isn't made yet.
    pub fn unprovisioned(run_id: &str, host_dir: &str, local: bool) -> Container {
        Container {
            run_id: run_id.to_string(),
            host_dir: host_dir.to_string(),
            container_dir: if local {
                host_dir.to_string()
            } else {
                CONTAINER_DIR.to_string()
            },
            local,
            input_path_map: Vec::new(),
            input_path_map_rev: HashMap::new(),
            try_counter: 1,
            runtime: RuntimeValues::default(),
            bind_input_files: true,
            last_exit_code: None,
        }
    }

    fn suffix(&self) -> String {
        if self.try_counter > 1 {
            self.try_counter.to_string()
        } else {
            String::new()
        }
    }

    pub fn host_work_dir(&self) -> String {
        py::join(&self.host_dir, &format!("work{}", self.suffix()))
    }

    pub fn host_stdout_txt(&self) -> String {
        py::join(&self.host_dir, &format!("stdout{}.txt", self.suffix()))
    }

    pub fn host_stderr_txt(&self) -> String {
        py::join(&self.host_dir, &format!("stderr{}.txt", self.suffix()))
    }

    /// The command's working directory, as the command sees it.
    pub fn container_work_dir(&self) -> String {
        if self.local {
            self.host_work_dir()
        } else {
            py::join(&self.container_dir, "work")
        }
    }

    /// `stdout()` as the command sees it.
    pub fn container_stdout_txt(&self) -> String {
        if self.local {
            self.host_stdout_txt()
        } else {
            py::join(&self.container_dir, "stdout.txt")
        }
    }

    /// `stderr()` as the command sees it.
    pub fn container_stderr_txt(&self) -> String {
        if self.local {
            self.host_stderr_txt()
        } else {
            py::join(&self.container_dir, "stderr.txt")
        }
    }

    pub fn input_container_path(&self, host_path: &str) -> Option<&str> {
        self.input_path_map
            .iter()
            .find(|(h, _)| h == host_path)
            .map(|(_, c)| c.as_str())
    }

    /// Container paths of all inputs (miniwdl's `input_path_map_rev` keys).
    pub fn input_container_paths(&self) -> impl Iterator<Item = &str> {
        self.input_path_map.iter().map(|(_, c)| c.as_str())
    }

    /// Map host paths of inputs into the container (miniwdl's `add_paths`).
    /// Directories end with `/`.
    pub fn add_paths<'a>(
        &mut self,
        host_paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), RunError> {
        let mut by_dir: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for host_path in host_paths {
            let strip = host_path.trim_end_matches('/');
            if self.input_container_path(host_path).is_none()
                && self.input_container_path(strip).is_none()
            {
                if !exists(strip) {
                    return Err(RunError::input(format!(
                        "input path not found: {host_path}"
                    )));
                }
                let paths = by_dir.entry(py::dirname(strip).to_string()).or_default();
                if !paths.iter().any(|p| p == host_path) {
                    paths.push(host_path.to_string());
                }
            }
        }
        for paths in by_dir.values() {
            if self.local {
                for host_path in paths {
                    self.insert_input(host_path.clone(), host_path.clone());
                }
                continue;
            }
            let based = py::join(&self.container_dir, "work/_miniwdl_inputs");
            let mut subd = "0".to_string();
            let container_path = |subd: &str, host_path: &str| {
                let mut p = py::join(
                    &py::join(&based, subd),
                    py::basename(host_path.trim_end_matches('/')),
                );
                if host_path.ends_with('/') {
                    p.push('/');
                }
                p
            };
            for host_path in paths {
                if self
                    .input_path_map_rev
                    .contains_key(&container_path(&subd, host_path))
                {
                    subd = (self.input_path_map.len() + 1).to_string();
                    break;
                }
            }
            for host_path in paths {
                let cp = container_path(&subd, host_path);
                self.insert_input(host_path.clone(), cp);
            }
        }
        Ok(())
    }

    fn insert_input(&mut self, host_path: String, container_path: String) {
        self.input_path_map_rev
            .insert(container_path.clone(), host_path.clone());
        self.input_path_map.push((host_path, container_path));
    }

    /// The copies to make of the inputs in the working directory, instead of
    /// mounting them (miniwdl's `copy_input_files`): each input's host path,
    /// ending with `/` for a directory, and where its copy goes. Once they're
    /// made, [`Container::inputs_copied`].
    pub fn input_copies(&self) -> Vec<(String, String)> {
        if self.local {
            return Vec::new();
        }
        self.input_path_map
            .iter()
            .map(|(host_path, container_path)| {
                (
                    host_path.clone(),
                    self.host_work_path(container_path.trim_end_matches('/')),
                )
            })
            .collect()
    }

    /// The inputs are in the working directory, so needn't be mounted.
    pub fn inputs_copied(&mut self) {
        if !self.local {
            self.bind_input_files = false;
        }
    }

    /// Map a path under the container working directory to the current host
    /// working directory.
    pub fn host_work_path(&self, container_path: &str) -> String {
        let strip = container_path.trim_end_matches('/');
        let rel = py::relpath(strip, &self.container_work_dir());
        let mut ans = if rel == "." {
            self.host_work_dir()
        } else {
            py::join(&self.host_work_dir(), &rel)
        };
        if container_path.ends_with('/') && !ans.ends_with('/') {
            ans.push('/');
        }
        ans
    }

    /// The host path of an input, or of a file or directory inside an input
    /// directory (miniwdl's `_input_host_path`).
    pub fn input_host_path(
        &self,
        container_path: &str,
    ) -> Result<Option<Option<String>>, RunError> {
        if !container_path.starts_with('/') {
            return Ok(None);
        }
        if let Some(h) = self.input_path_map_rev.get(container_path) {
            return Ok(Some(Some(h.clone())));
        }
        let components: Vec<&str> = container_path.trim_matches('/').split('/').collect();
        // inside the container, inputs are at least 6 components deep
        let lowest = if self.local { 0 } else { 5 };
        let mut i = components.len().saturating_sub(1);
        while i > lowest {
            let prefix = format!("/{}/", components[..i].join("/"));
            if let Some(host_parent) = self.input_path_map_rev.get(&prefix) {
                let mut host_path = host_parent.trim_end_matches('/').to_string();
                for c in &components[i..] {
                    host_path = py::join(&host_path, c);
                }
                if container_path.ends_with('/') {
                    host_path.push('/');
                }
                if !path_really_within(&host_path, host_parent) {
                    return Err(RunError::input(format!(
                        "task inputs attempted to use a non-input or non-existent path {container_path}"
                    )));
                }
                return Ok(Some(Some(host_path)));
            }
            i -= 1;
        }
        Ok(None)
    }

    /// The host path of a file or directory (ending with `/`) the command refers
    /// to, or `None` if it doesn't exist (miniwdl's `host_path`).
    pub fn host_path(
        &self,
        container_path: &str,
        inputs_only: bool,
    ) -> Result<Option<String>, RunError> {
        let mut container_path = container_path.to_string();
        if container_path.starts_with('/') {
            if container_path == self.container_stdout_txt() {
                return Ok(Some(self.host_stdout_txt()));
            }
            if container_path == self.container_stderr_txt() {
                return Ok(Some(self.host_stderr_txt()));
            }
            if let Some(found) = self.input_host_path(&container_path)? {
                let isdir = container_path.ends_with('/');
                return Ok(found.filter(|h| if isdir { is_dir(h) } else { is_file(h) }));
            }
            if inputs_only {
                return Err(RunError::input(format!(
                    "task inputs attempted to use a non-input or non-existent path {container_path}"
                )));
            }
            let mut rel = py::relpath(&container_path, &self.container_work_dir());
            if container_path.ends_with('/') && !rel.ends_with('/') {
                rel.push('/');
            }
            if rel.starts_with("../") {
                return Err(RunError::output(format!(
                    "task outputs attempted to use a path outside its working directory: {container_path}"
                )));
            }
            container_path = rel;
        }
        let mut ans = py::join(&self.host_work_dir(), &container_path);
        let isdir = container_path.ends_with('/');
        if isdir && !ans.ends_with('/') {
            ans.push('/');
        }
        if !(if isdir { is_dir(&ans) } else { is_file(&ans) }) {
            return Ok(None);
        }
        if !path_really_within(&ans, &self.host_work_dir()) {
            return Err(RunError::output(format!(
                "task outputs attempted to use a path outside its working directory: {container_path}"
            )));
        }
        if isdir && !self.input_path_map.is_empty() {
            let dir = &ans[..ans.len() - 1];
            if path_really_within(&self.host_work_dir(), dir)
                || path_really_within(dir, &py::join(&self.host_work_dir(), "_miniwdl_inputs"))
            {
                return Err(RunError::output(format!(
                    "unusable output directory: {container_path}"
                )));
            }
        }
        Ok(Some(ans))
    }

    /// Create a mount point that may not exist yet, so that it belongs to the
    /// invoking user.
    pub fn touch_mount_point(&self, host_path: &str) -> Result<(), PathError> {
        if host_path.ends_with('/') {
            make_dirs(host_path)
        } else {
            make_dirs(py::dirname(host_path))?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(host_path)
                .map_err(at(host_path))?;
            Ok(())
        }
    }

    /// The mounts for the command (miniwdl's `prepare_mounts`), creating mount
    /// points as needed.
    pub fn prepare_mounts(&self) -> Result<Vec<Mount>, PathError> {
        let mut mounts = Vec::new();
        if self.bind_input_files {
            for (host_path, container_path) in &self.input_path_map {
                let mount_point = self.host_work_path(container_path);
                if !exists(&mount_point) {
                    let mut p = mount_point.clone();
                    if container_path.ends_with('/') && !p.ends_with('/') {
                        p.push('/');
                    }
                    self.touch_mount_point(&p)?;
                }
                mounts.push(Mount {
                    container_path: container_path.trim_end_matches('/').to_string(),
                    host_path: host_path.trim_end_matches('/').to_string(),
                    writable: false,
                });
            }
        }
        mounts.push(Mount {
            container_path: py::join(&self.container_dir, "command"),
            host_path: py::join(&self.host_dir, "command"),
            writable: false,
        });
        if !exists(&self.host_stdout_txt()) {
            self.touch_mount_point(&self.host_stdout_txt())?;
        }
        mounts.push(Mount {
            container_path: py::join(&self.container_dir, "stdout.txt"),
            host_path: self.host_stdout_txt(),
            writable: true,
        });
        if !exists(&self.host_stderr_txt()) {
            self.touch_mount_point(&self.host_stderr_txt())?;
        }
        mounts.push(Mount {
            container_path: py::join(&self.container_dir, "stderr.txt"),
            host_path: self.host_stderr_txt(),
            writable: true,
        });
        mounts.push(Mount {
            container_path: py::join(&self.container_dir, "work"),
            host_path: self.host_work_dir(),
            writable: true,
        });
        Ok(mounts)
    }

    /// Whether the command's exit status means success.
    pub fn success_exit_code(&self, exit_code: i64) -> bool {
        match &self.runtime.return_codes {
            None => exit_code == 0,
            Some(ReturnCodes::Any) => true,
            Some(ReturnCodes::One(c)) => exit_code == *c,
            Some(ReturnCodes::List(l)) => l.contains(&exit_code),
        }
    }

    /// Start over in a new working directory, for a retry.
    pub fn reset(&mut self) -> Result<(), PathError> {
        self.try_counter += 1;
        self.bind_input_files = true;
        make_dirs(&self.host_work_dir())
    }

    /// Everything but the logs, for [`delete_artifacts`] (miniwdl's
    /// `delete_work`).
    pub fn work_artifacts(&self, delete_streams: bool) -> Vec<String> {
        let mut to_delete = vec![
            self.host_work_dir(),
            py::join(&self.host_dir, "write_"),
            py::join(&self.host_dir, "command"),
        ];
        if delete_streams {
            to_delete.push(self.host_stdout_txt());
            to_delete.push(self.host_stderr_txt());
            to_delete.push(format!("{}.offset", self.host_stderr_txt()));
        }
        to_delete
    }

    /// Validate and store the evaluated `runtime {}` values (miniwdl's
    /// `process_runtime`).
    pub fn process_runtime(
        &mut self,
        logger: &Logger,
        settings: &Settings,
        runtime_eval: &[(String, Value)],
        limits: HostLimits,
        doc: &SourcePos,
    ) -> Result<(), RunError> {
        let get = |k: &str| runtime_eval.iter().find(|(n, _)| n == k).map(|(_, v)| v);
        let ev = |e| RunError::from_eval(e, doc);
        let string = |v: &Value| -> Result<String, RunError> {
            Ok(v.coerce(&Type::string())
                .map_err(ev)?
                .as_str()
                .unwrap_or_default()
                .to_string())
        };
        let ans = &mut self.runtime;
        if let Some(df) = get("inlineDockerfile") {
            let items = match &df.data {
                Data::Array(a) => a.items.iter().map(|v| v.resolved(df.expr)).collect(),
                _ => vec![df.clone()],
            };
            let lines = items.iter().map(string).collect::<Result<Vec<_>, _>>()?;
            ans.inline_dockerfile = Some(lines.join("\n"));
        } else if let Some(v) = get("container").or_else(|| get("docker")) {
            let v = match &v.data {
                Data::Array(a) if !a.items.is_empty() => a.items[0].resolved(v.expr),
                _ => v.clone(),
            };
            ans.docker = Some(string(&v)?);
        }
        if let Some(v) = get("docker_network") {
            ans.docker_network = Some(string(v)?);
        }
        if let Some(Data::Boolean(true)) = get("privileged").map(|v| &v.data) {
            if settings.allow_privileged {
                ans.privileged = Some(true);
            } else {
                logger.warning(
                    "runtime.privileged ignored; to enable, set configuration \
                     [task_runtime] allow_privileged = true (security+portability warning)",
                );
            }
        }
        if let Some(v) = get("cpu") {
            let x = v.coerce(&Type::float()).map_err(ev)?;
            let Data::Float(x) = x.data else {
                unreachable!("coerced to Float")
            };
            let cpu_value = x.ceil() as i64;
            let mut cpu_max = settings.cpu_max;
            if cpu_max == 0 {
                cpu_max = limits.cpu;
            }
            let cpu = 1.max(if cpu_value <= cpu_max || cpu_max < 0 {
                cpu_value
            } else {
                cpu_max
            });
            if cpu != cpu_value {
                logger.warning(msg!(
                    "runtime.cpu adjusted to host limit",
                    original = cpu_value,
                    adjusted = cpu
                ));
            }
            ans.cpu = Some(cpu);
        }
        if let Some(v) = get("memory") {
            let memory_str = string(v)?;
            let mut memory_bytes = parse_byte_size(&memory_str).ok_or_else(|| {
                RunError::runtime(format!("invalid setting of runtime.memory, {memory_str}"))
            })?;
            let memory_max_str = settings.memory_max.trim();
            let mut memory_max = if memory_max_str == "-1" {
                -1
            } else {
                parse_byte_size(memory_max_str).ok_or_else(|| {
                    RunError::runtime(format!("invalid byte size string, {memory_max_str}"))
                })?
            };
            if memory_max == 0 {
                memory_max = limits.mem_bytes;
            }
            if memory_max > 0 && memory_bytes > memory_max {
                logger.warning(msg!(
                    "runtime.memory adjusted to host limit",
                    original = memory_bytes,
                    adjusted = memory_max
                ));
                memory_bytes = memory_max;
            }
            ans.memory_reservation = Some(memory_bytes);
            if settings.memory_limit_multiplier > 0.0 {
                ans.memory_limit =
                    Some((settings.memory_limit_multiplier * memory_bytes as f64) as i64);
            }
        }
        let int = |v: &Value| -> Result<i64, RunError> {
            match v.coerce(&Type::int()).map_err(ev)?.data {
                Data::Int(i) => Ok(i),
                _ => unreachable!("coerced to Int"),
            }
        };
        if let Some(v) = get("maxRetries") {
            ans.max_retries = Some(0.max(int(v)?));
        }
        if let Some(v) = get("preemptible") {
            ans.preemptible = Some(0.max(int(v)?));
        }
        if let Some(v) = get("returnCodes") {
            ans.return_codes = match &v.data {
                Data::String(s) if &**s == "*" => Some(ReturnCodes::Any),
                Data::Int(i) => Some(ReturnCodes::One(*i)),
                Data::Array(a) => a
                    .items
                    .iter()
                    .map(|x| int(x).ok())
                    .collect::<Option<Vec<_>>>()
                    .map(ReturnCodes::List),
                _ => None,
            };
            if ans.return_codes.is_none() {
                return Err(RunError::runtime("invalid setting of runtime.returnCodes"));
            }
        }
        if let Some(v) = get("gpu") {
            let Data::Boolean(b) = v.data else {
                return Err(RunError::runtime("invalid setting of runtime.gpu"));
            };
            ans.gpu = Some(b);
        }
        if settings.backend.is_cluster() {
            // (as the miniwdl-slurm plugin reads them)
            let slurm = &mut ans.slurm;
            if let Some(v) = get("time_minutes") {
                slurm.time_minutes = Some(int(v)?);
            }
            for (k, field) in [
                ("slurm_account", &mut slurm.account),
                ("slurm_account_gpu", &mut slurm.account_gpu),
                ("slurm_partition", &mut slurm.partition),
                ("slurm_partition_gpu", &mut slurm.partition_gpu),
            ] {
                if let Some(v) = get(k) {
                    *field = Some(string(v)?);
                }
            }
            if let Some(v) = get("gpuCount") {
                slurm.gpu_count = Some(1.max(int(v)?));
            }
            if let Some(v) = get("gpuType") {
                slurm.gpu_type = Some(string(v)?);
            }
            if let Some(v) = get("slurm_constraint") {
                slurm.constraint = Some(string(v)?);
            }
        }
        Ok(())
    }
}

/// `shutil.copytree(src, dst, symlinks=False)`
/// Delete those of `paths` that are there, returning them.
pub fn delete_artifacts(paths: Vec<String>) -> std::io::Result<Vec<String>> {
    let mut deleted = Vec::new();
    for p in paths {
        if is_dir(&p) {
            rmtree_atomic(&p)?;
            deleted.push(p);
        } else if is_file(&p) {
            let _ = fs::remove_file(&p);
            deleted.push(p);
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> String {
        let dir = std::env::temp_dir().join(format!(
            "ugc-container-test-{}",
            super::super::fs::unique_suffix()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn inputs_map_into_the_container() {
        let base = scratch();
        let run = py::join(&base, "run");
        let a = py::join(&base, "a");
        let b = py::join(&base, "b");
        for d in [&a, &b] {
            fs::create_dir_all(py::join(d, "dir")).unwrap();
            fs::write(py::join(d, "x.txt"), "x").unwrap();
            fs::write(py::join(d, "dir/y.txt"), "y").unwrap();
        }
        let mut c = Container::new("call-t", &run, false).unwrap();
        let ax = py::join(&a, "x.txt");
        let bx = py::join(&b, "x.txt");
        let adir = format!("{}/", py::join(&a, "dir"));
        c.add_paths([ax.as_str(), adir.as_str()]).unwrap();
        c.add_paths([bx.as_str()]).unwrap();
        let inputs = "/mnt/miniwdl_task_container/work/_miniwdl_inputs";
        assert_eq!(
            c.input_container_path(&ax),
            Some(format!("{inputs}/0/x.txt").as_str())
        );
        assert_eq!(
            c.input_container_path(&adir),
            Some(format!("{inputs}/0/dir/").as_str())
        );
        // a colliding basename goes in a new subdirectory
        assert_eq!(
            c.input_container_path(&bx),
            Some(format!("{inputs}/3/x.txt").as_str())
        );
        // files inside an input directory
        assert_eq!(
            c.host_path(&format!("{inputs}/0/dir/y.txt"), true).unwrap(),
            Some(py::join(&a, "dir/y.txt"))
        );
        assert!(c.host_path("/etc/passwd", true).is_err());
        // outputs in the working directory
        fs::write(py::join(&c.host_work_dir(), "out.txt"), "o").unwrap();
        assert_eq!(
            c.host_path("out.txt", false).unwrap(),
            Some(py::join(&c.host_work_dir(), "out.txt"))
        );
        assert_eq!(
            c.host_path("/mnt/miniwdl_task_container/work/out.txt", false)
                .unwrap(),
            Some(py::join(&c.host_work_dir(), "out.txt"))
        );
        assert_eq!(c.host_path("missing.txt", false).unwrap(), None);
        assert!(c.host_path("/mnt/miniwdl_task_container/x", false).is_err());
        assert_eq!(
            c.host_path("/mnt/miniwdl_task_container/stdout.txt", false)
                .unwrap(),
            Some(py::join(&run, "stdout.txt"))
        );
        c.reset().unwrap();
        assert_eq!(c.host_work_dir(), py::join(&run, "work2"));
        fs::remove_dir_all(&base).unwrap();
    }
}
