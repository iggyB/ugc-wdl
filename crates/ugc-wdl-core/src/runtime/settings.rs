//! The configuration options the runtime uses, read once up front.

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use super::backend::{BackendKind, UnknownBackend};

use crate::config::{Config, ConfigError};

/// Runtime options from `[scheduler]`, `[file_io]`, `[task_runtime]`,
/// `[docker_swarm]`, `[singularity]`, `[slurm]`, `[call_cache]`,
/// `[download_cache]` and the downloaders' sections.
#[derive(Debug, Clone)]
pub struct Settings {
    pub backend: BackendKind,
    /// `[scheduler] task_concurrency`, 0 for the number of CPUs.
    pub task_concurrency: i64,
    /// `[scheduler] download_concurrency`, 0 for no limit beyond
    /// `task_concurrency`.
    pub download_concurrency: i64,
    /// `[scheduler] subworkflow_concurrency`: how many subworkflow calls of
    /// one nesting depth run at once, 0 for the larger of `task_concurrency`
    /// and the number of CPUs.
    pub subworkflow_concurrency: i64,
    pub fail_fast: bool,
    pub scatter_tag_max: i64,

    pub root: String,
    pub allow_any_input: bool,
    pub copy_input_files: bool,
    pub copy_input_files_for: Vec<String>,
    pub chown: bool,
    pub output_hardlinks: bool,
    pub use_relative_output_paths: bool,
    /// `[file_io] delete_work`, lowercased: `always`, `success`, `failure` or other.
    pub delete_work: String,
    pub mount_tmpdir: bool,
    pub mount_tmpdir_for: Vec<String>,

    pub cpu_max: i64,
    /// `[task_runtime] memory_max`, as written.
    pub memory_max: String,
    pub memory_limit_multiplier: f64,
    /// `[task_runtime] memory_retry_multiplier`: how much more memory to ask
    /// for after an attempt runs out.
    pub memory_retry_multiplier: f64,
    /// `[task_runtime] hook_retries`: also ask the task hook before each
    /// retry of a task, not only before its first attempt.
    pub task_hook_retries: bool,
    /// `[task_runtime] hook`: the command of the task hook, if there is one
    /// (see `runtime::hook`).
    pub task_hook: Vec<String>,
    /// Every option of the configuration that has a value, by section, for
    /// the hook to read.
    pub all_options: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    /// `[task_runtime] defaults`, in order.
    pub runtime_defaults: Vec<(String, Json)>,
    /// `[task_runtime] download_defaults`, for the tasks that download inputs.
    pub download_runtime_defaults: Vec<(String, Json)>,
    pub as_user: bool,
    pub placeholder_regex: String,
    pub command_shell: String,
    pub command_preamble: String,
    /// `[task_runtime] env`: variables to set, or (`None`) pass through.
    pub env: Vec<(String, Option<String>)>,
    pub allow_privileged: bool,
    pub old_command_dedent: bool,

    pub allow_networks: Vec<String>,
    /// `[podman] exe`: the command, with any global options.
    pub podman_exe: Vec<String>,
    /// `[udocker] exe`: the command, with any global options.
    pub udocker_exe: Vec<String>,
    /// `[udocker] run_options`, for `udocker run`.
    pub udocker_run_options: Vec<String>,
    /// `[singularity] exe`: the command, with any global options.
    pub singularity_exe: Vec<String>,
    /// `[singularity] run_options`, for `singularity exec`.
    pub singularity_run_options: Vec<String>,
    /// `[singularity] image_cache`: where to keep pulled images, or empty.
    pub singularity_image_cache: String,
    /// `[slurm] extra_args`, for every `sbatch`.
    pub slurm_extra_args: Vec<String>,
    /// `[slurm] wait`: submit with `sbatch --wait`, one process per job.
    pub slurm_wait: bool,
    /// `[slurm] scratch_env`: the variable that names a job's scratch
    /// directory on its node, to have in the task's container; empty for
    /// none.
    pub slurm_scratch_env: String,
    /// `[slurm] scratch_mount`: where that directory goes in the container.
    pub slurm_scratch_mount: String,
    /// `[slurm] time_retry_multiplier`: how much more time to ask for after
    /// an attempt's job runs out of it.
    pub slurm_time_retry_multiplier: f64,
    /// `[slurm] time_minutes_max`: the most minutes such a retry asks for; 0
    /// for no limit.
    pub slurm_time_minutes_max: i64,
    /// `[slurm] lost_after`: the seconds a job may be missing from `squeue`
    /// while the accounting has it as not ended, before it's given up as
    /// lost; 0 for no limit.
    pub slurm_lost_after: i64,
    /// Whether to also write `workflow.log.json` and `task.log.json`.
    pub log_json: bool,

    /// `[call_cache] get`: reuse the outputs of earlier calls.
    pub call_cache_get: bool,
    /// `[call_cache] put`: store calls' outputs for reuse.
    pub call_cache_put: bool,
    /// `[call_cache] dir`, joined to `root` if relative.
    pub call_cache_dir: String,
    /// `[call_cache] claim`: claim a call's cache key before computing it, and
    /// wait for the result of a run that claimed it first (see
    /// [`super::claim`]).
    pub call_cache_claim: bool,
    /// `[call_cache] claim_stale_after`: the seconds after which a claim that
    /// its holder no longer keeps fresh is taken over.
    pub call_cache_claim_stale_after: f64,

    /// `[download_cache] get`: use input files downloaded by earlier runs.
    pub download_cache_get: bool,
    /// `[download_cache] put`: keep downloaded input files for later runs.
    pub download_cache_put: bool,
    /// `[download_cache] dir`, joined to `root` if relative.
    pub download_cache_dir: String,
    pub download_cache_ignore_query: bool,
    pub download_cache_enable_patterns: Vec<String>,
    pub download_cache_disable_patterns: Vec<String>,
    pub download_cache_flock: bool,

    /// `[download_aria2c] docker`: the image for downloading http(s) and ftp URIs.
    pub aria2c_docker: String,
    /// `[download_awscli] docker`, for s3:// URIs.
    pub awscli_docker: String,
    /// `[download_awscli] host_credentials`: pass the AWS credentials in the
    /// environment on to the download.
    pub awscli_host_credentials: bool,
    /// `[download_gsutil] docker`, for gs:// URIs.
    pub gsutil_docker: String,

    /// Whether the document was checked with optional types' quantifiers
    /// (not `--no-quant-check`), which evaluation re-checks a few
    /// expressions with.
    pub check_quant: bool,
}

/// An error in the configuration.
#[derive(Debug)]
pub struct SettingsError(pub String);

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<ConfigError> for SettingsError {
    fn from(e: ConfigError) -> Self {
        SettingsError(e.to_string())
    }
}

fn strings(config: &Config, section: &str, key: &str) -> Result<Vec<String>, SettingsError> {
    Ok(config
        .get_list(section, key)?
        .into_iter()
        .map(|v| match v {
            serde_json::Value::String(s) => s,
            other => other.to_string(),
        })
        .collect())
}

/// A JSON object option, keeping its members' order.
pub fn ordered_dict(
    config: &Config,
    section: &str,
    key: &str,
) -> Result<Vec<(String, Json)>, SettingsError> {
    let text = config.get(section, key)?;
    match Json::loads(&text) {
        Ok(Json::Object(members)) => Ok(members),
        _ => Err(SettingsError(format!(
            "invalid configuration [{section}] {key}: expected a JSON object"
        ))),
    }
}

impl Settings {
    pub fn load(config: &Config) -> Result<Settings, SettingsError> {
        let backend: BackendKind = config
            .get("scheduler", "container_backend")?
            .parse()
            .map_err(|e: UnknownBackend| SettingsError(e.to_string()))?;
        let env = ordered_dict(config, "task_runtime", "env")?
            .into_iter()
            .map(|(k, v)| {
                let v = match v {
                    Json::Null => None,
                    Json::Str(s) => Some(s),
                    other => Some(json_str(&other)),
                };
                (k, v)
            })
            .collect();
        let backend_name = config.get("call_cache", "backend")?;
        if backend_name != "dir" {
            return Err(SettingsError(format!(
                "unknown [call_cache] backend {backend_name}: ugc-wdl only has `dir`"
            )));
        }
        let slurm_extra_args = if backend.is_cluster() {
            py::shlex_split(&config.get("slurm", "extra_args")?).map_err(|e| {
                SettingsError(format!("invalid configuration [slurm] extra_args: {e}"))
            })?
        } else {
            Vec::new()
        };
        let root = config.get("file_io", "root")?;
        let call_cache_dir = config.get("call_cache", "dir")?;
        let call_cache_dir = if call_cache_dir.starts_with('/') {
            call_cache_dir
        } else {
            py::join(&root, &call_cache_dir)
        };
        let download_cache_dir = config.get("download_cache", "dir")?;
        let download_cache_dir = if download_cache_dir.starts_with('/') {
            download_cache_dir
        } else {
            py::join(&root, &download_cache_dir)
        };
        Ok(Settings {
            backend,
            task_concurrency: config.get_int("scheduler", "task_concurrency")?,
            download_concurrency: config.get_int("scheduler", "download_concurrency")?,
            subworkflow_concurrency: config.get_int("scheduler", "subworkflow_concurrency")?,
            fail_fast: config.get_bool("scheduler", "fail_fast")?,
            scatter_tag_max: config.get_int("scheduler", "scatter_tag_max")?,
            root,
            allow_any_input: config.get_bool("file_io", "allow_any_input")?,
            copy_input_files: config.get_bool("file_io", "copy_input_files")?,
            copy_input_files_for: strings(config, "file_io", "copy_input_files_for")?,
            chown: config.get_bool("file_io", "chown")?,
            output_hardlinks: config.get_bool("file_io", "output_hardlinks")?,
            use_relative_output_paths: config.get_bool("file_io", "use_relative_output_paths")?,
            delete_work: config.get("file_io", "delete_work")?.trim().to_lowercase(),
            mount_tmpdir: config.get_bool("file_io", "mount_tmpdir")?,
            mount_tmpdir_for: strings(config, "file_io", "mount_tmpdir_for")?,
            cpu_max: config.get_int("task_runtime", "cpu_max")?,
            memory_max: config.get("task_runtime", "memory_max")?,
            memory_limit_multiplier: config.get_float("task_runtime", "memory_limit_multiplier")?,
            memory_retry_multiplier: config.get_float("task_runtime", "memory_retry_multiplier")?,
            task_hook: strings(config, "task_runtime", "hook")?,
            task_hook_retries: config.get_bool("task_runtime", "hook_retries")?,
            all_options: config.all_options(),
            runtime_defaults: ordered_dict(config, "task_runtime", "defaults")?,
            download_runtime_defaults: ordered_dict(config, "task_runtime", "download_defaults")?,
            as_user: config.get_bool("task_runtime", "as_user")?,
            placeholder_regex: config.get("task_runtime", "placeholder_regex")?,
            command_shell: config.get("task_runtime", "command_shell")?,
            command_preamble: config.get("task_runtime", "command_preamble")?,
            env,
            allow_privileged: config.get_bool("task_runtime", "allow_privileged")?,
            old_command_dedent: config.get_bool("task_runtime", "old_command_dedent")?,
            allow_networks: strings(config, "docker_swarm", "allow_networks")?,
            podman_exe: strings(config, "podman", "exe")?,
            udocker_exe: strings(config, "udocker", "exe")?,
            udocker_run_options: strings(config, "udocker", "run_options")?,
            singularity_exe: strings(config, "singularity", "exe")?,
            singularity_run_options: strings(config, "singularity", "run_options")?,
            singularity_image_cache: config.get("singularity", "image_cache")?,
            slurm_extra_args,
            slurm_wait: config.get_bool("slurm", "wait")?,
            slurm_scratch_env: {
                let name = config.get("slurm", "scratch_env")?;
                let mut chars = name.chars();
                let ok = match chars.next() {
                    None => true,
                    Some(c) => {
                        (c.is_ascii_alphabetic() || c == '_')
                            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
                    }
                };
                if !ok {
                    return Err(SettingsError(format!(
                        "configuration option [slurm] scratch_env should be the name of an \
                         environment variable, not {name}"
                    )));
                }
                name
            },
            slurm_scratch_mount: {
                let mount = config.get("slurm", "scratch_mount")?;
                if !mount.starts_with('/') || mount.contains(':') {
                    return Err(SettingsError(format!(
                        "configuration option [slurm] scratch_mount should be an absolute \
                         path in the container, not {mount}"
                    )));
                }
                mount
            },
            slurm_time_retry_multiplier: config.get_float("slurm", "time_retry_multiplier")?,
            slurm_time_minutes_max: config.get_int("slurm", "time_minutes_max")?,
            slurm_lost_after: config.get_int("slurm", "lost_after")?,
            log_json: config.get_bool("logging", "json").unwrap_or(false),
            call_cache_get: config.get_bool("call_cache", "get")?,
            call_cache_put: config.get_bool("call_cache", "put")?,
            call_cache_dir,
            call_cache_claim: config.get_bool("call_cache", "claim")?,
            call_cache_claim_stale_after: config.get_float("call_cache", "claim_stale_after")?,
            download_cache_get: config.get_bool("download_cache", "get")?,
            download_cache_put: config.get_bool("download_cache", "put")?,
            download_cache_dir,
            download_cache_ignore_query: config.get_bool("download_cache", "ignore_query")?,
            download_cache_enable_patterns: strings(config, "download_cache", "enable_patterns")?,
            download_cache_disable_patterns: strings(config, "download_cache", "disable_patterns")?,
            download_cache_flock: config.get_bool("download_cache", "flock")?,
            aria2c_docker: config.get("download_aria2c", "docker")?,
            awscli_docker: config.get("download_awscli", "docker")?,
            awscli_host_credentials: config.get_bool("download_awscli", "host_credentials")?,
            gsutil_docker: config.get("download_gsutil", "docker")?,
            check_quant: true,
        })
    }

    /// Whether to copy input files into the working directory of `task`.
    pub fn copy_inputs_for(&self, task: &str) -> bool {
        self.copy_input_files || self.copy_input_files_for.iter().any(|t| t == task)
    }

    /// Whether to give `task` a temporary directory in its working directory.
    pub fn mount_tmpdir_for(&self, task: &str) -> bool {
        self.mount_tmpdir || self.mount_tmpdir_for.iter().any(|t| t == task)
    }
}

/// Python's `str()` of a JSON value loaded from configuration.
fn json_str(j: &Json) -> String {
    match j {
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        Json::Str(s) => s.clone(),
        Json::Float(x) => ugc_wdl_lang::py::float_repr(*x),
        other => other.dumps(None),
    }
}
