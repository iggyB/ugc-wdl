//! Running one task (miniwdl's `WDL.runtime.task`): the run directory and log,
//! evaluating inputs, `runtime {}` and the command, deciding on retries, and
//! evaluating and linking outputs. Starting the command is up to the driver
//! and its backend, between [`TaskRun::ready_attempt`] and
//! [`TaskRun::end_attempt`], and so is the file work that can take long
//! ([`super::filework`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::{Env, Evaluator};
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::typed::{Command, Decl, ExprKind, StringPart, Task};
use ugc_wdl_lang::types::Type;
use ugc_wdl_lang::value::{Data, EvalErrorKind, Value};
use ugc_wdl_lang::{Version, py};

use super::backend::BackendKind;
use super::cache::{AddPaths, CallCache};
use super::container::{Container, HostLimits, delete_artifacts};
use super::error::{Class, Exe, RunError, SourcePos};
use super::filework::{self, Chores};
use super::fs::{
    at, exists, is_dir, is_file, lock_for_run, provision_run_dir, really_within, walk, write_atomic,
};
use super::graph::{expr_referees, visit_expr};
use super::hook;
use super::log::{LogFile, Logger, abbreviated};
use super::outputs::{link_outputs, warn_output_basename_collisions, warn_struct_extra};
use super::settings::Settings;
use super::stdlib::{TaskFiles, downloadable, resolve_source_relative_path, source_dir};
use super::values::{
    fspaths, rewrite_env_paths, rewrite_value_paths, strip_leading_whitespace, values_to_json,
    write_values_json,
};
use crate::msg;

/// The document a task or workflow comes from.
#[derive(Debug, Clone)]
pub struct Source {
    pub uri: String,
    pub abspath: String,
    pub version: ugc_wdl_lang::Version,
}

impl Source {
    pub fn pos(&self, pos: ugc_wdl_lang::Pos) -> SourcePos {
        SourcePos {
            uri: self.uri.clone(),
            abspath: self.abspath.clone(),
            line: pos.line,
            column: pos.column,
        }
    }
}

/// How an attempt at running the command ended.
#[derive(Debug)]
pub enum AttemptEnd {
    /// The command exited with this status.
    Exited(i64),
    /// The backend failed to run it.
    Failed(RunError),
}

/// What to do after an attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Succeeded,
    /// Another attempt, after these chores.
    Retry(Chores),
}

/// A task being run.
pub struct TaskRun {
    pub run_id: String,
    pub task: Rc<Task>,
    pub source: Source,
    pub run_dir: String,
    pub logger: Logger,
    log_files: Vec<LogFile>,
    /// The lock on the log of a run of its own (the top-level task's, or a
    /// download's), which shows that it's going.
    lock: Option<fs::File>,
    pub container: RefCell<Container>,
    /// Values of the inputs and declarations, with container paths.
    env: Env,
    /// The evaluated command.
    pub command: String,
    retries: i64,
    interruptions: i64,
    /// The error of the attempt that is being retried, for the task hook and
    /// for a hook that says not to retry.
    last_failure: Option<RunError>,
    settings: Rc<Settings>,
    /// The directory of the task's WDL source (for WDL 1.2's relative paths).
    source_dir: String,
    /// The paths relative to the source that the task used, for the call cache.
    add_paths: RefCell<AddPaths>,
    /// WDL 1.2: the runtime information the command and outputs see as `task`,
    /// but for `attempt` and `return_code`.
    task_info: Vec<(String, Json)>,
    /// Whether the command uses `task.attempt`, so that it's evaluated again for
    /// each attempt.
    command_uses_attempt: bool,
    /// Whether it uses `task.memory`, so that it's evaluated again when a retry
    /// asks for more memory.
    command_uses_memory: bool,
    /// Whether [`TaskRun::raise_memory`] raised the memory since the command
    /// was evaluated.
    memory_raised: bool,
    /// How far the stderr of the current attempt has been logged.
    stderr_offset: u64,
    /// The offset last written to the `.offset` file.
    stderr_offset_written: Option<u64>,
    stderr_broken: bool,
}

/// An identifier for the thread running a task, for the "task setup" log line.
fn thread_ident() -> u64 {
    // SAFETY: pthread_self has no preconditions.
    unsafe { libc::pthread_self() as u64 }
}

impl TaskRun {
    /// Create the run directory and log, and write `inputs.json`. The run
    /// directory is under `parent_dir` (or is `parent_dir` itself when it ends in
    /// `/.`).
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        settings: Rc<Settings>,
        logger_prefix: &Logger,
        task: Rc<Task>,
        source: Source,
        inputs: &Env,
        run_id: &str,
        parent_dir: Option<&str>,
        top_level: bool,
    ) -> Result<TaskRun, RunError> {
        let run_dir = provision_run_dir(&task.name, parent_dir, top_level)
            .map_err(|(e, path)| RunError::os(&e, &path))?;
        let logger = logger_prefix.child(&format!("t:{run_id}"));
        let logfile = py::join(&run_dir, "task.log");
        let mut log_files = vec![
            logger
                .add_file(&logfile, false)
                .map_err(|e| RunError::os(&e, &logfile))?,
        ];
        let lock = top_level.then(|| lock_for_run(&logfile)).flatten();
        if settings.log_json {
            let json = format!("{logfile}.json");
            log_files.push(logger.add_file(&json, true).map_err(at(&json))?);
        }
        logger.notice(msg!(
            "task setup",
            name = task.name,
            source = source.uri,
            line = task.pos.line,
            column = task.pos.column,
            dir = run_dir,
            thread = thread_ident()
        ));
        let local = matches!(
            settings.backend,
            BackendKind::Local | BackendKind::SlurmLocal
        );
        let task_source_dir = source_dir(&source.abspath);
        let mut run = TaskRun {
            run_id: run_id.to_string(),
            task,
            source,
            run_dir: run_dir.clone(),
            logger,
            log_files,
            lock,
            container: RefCell::new(Container::unprovisioned(run_id, &run_dir, local)),
            env: Bindings::new(),
            command: String::new(),
            retries: 0,
            interruptions: 0,
            last_failure: None,
            settings,
            source_dir: task_source_dir,
            add_paths: RefCell::default(),
            task_info: Vec::new(),
            command_uses_attempt: false,
            command_uses_memory: false,
            memory_raised: false,
            stderr_offset: 0,
            stderr_offset_written: None,
            stderr_broken: false,
        };
        if let Err(e) = write_values_json(inputs, &py::join(&run_dir, "inputs.json"), "") {
            return Err(run.fail(e));
        }
        Ok(run)
    }

    pub fn exe(&self) -> Exe {
        Exe {
            task: true,
            name: self.task.name.clone(),
            pos: self.source.pos(self.task.pos),
        }
    }

    fn doc_pos(&self) -> SourcePos {
        self.source.pos(self.task.pos)
    }

    /// Evaluate the inputs, declarations, `runtime {}` and the command. The
    /// input URIs have been downloaded: `inputs` has the local copies instead.
    pub fn prepare(&mut self, inputs: &Env, limits: HostLimits) -> Result<(), RunError> {
        {
            let local = self.container.borrow().local;
            let c = Container::new(&self.run_id, &self.run_dir, local)?;
            *self.container.borrow_mut() = c;
        }
        self.eval_inputs(inputs)?;
        self.eval_runtime(inputs, limits)?;
        if self.source.version >= Version::V1_2 {
            self.task_info = self.task_info(limits);
            self.command_uses_attempt = command_uses_task(&self.task.command, "attempt");
            self.command_uses_memory = command_uses_task(&self.task.command, "memory");
        }
        self.command = self.eval_command()?;
        Ok(())
    }

    /// What to give the task hook, if one is configured and this is a task
    /// of the user's (not one of the downloads): the hook's command, and its
    /// input. `attempt` is the attempt about to be made; before a retry
    /// (`attempt` over 1) the hook is asked only with `[task_runtime]
    /// hook_retries`, and told how the attempt before ended (`ran_out`:
    /// whether of memory, and of time).
    pub fn hook_request(
        &self,
        call_path: &str,
        limits: HostLimits,
        attempt: u32,
        ran_out: (bool, bool),
    ) -> Option<(Vec<String>, String)> {
        if self.settings.task_hook.is_empty() || self.run_id.starts_with("download-") {
            return None;
        }
        if attempt > 1 && !self.settings.task_hook_retries {
            return None;
        }
        let previous = (attempt > 1).then(|| {
            let mut fields = self
                .last_failure
                .as_ref()
                .map(RunError::json)
                .unwrap_or_default();
            fields.push(("out_of_memory".into(), Json::Bool(ran_out.0)));
            fields.push(("timed_out".into(), Json::Bool(ran_out.1)));
            fields
        });
        let container = self.container.borrow();
        let subject = hook::Subject {
            task: &self.task.name,
            call: &self.run_id,
            call_path,
            run_dir: &self.run_dir,
            runtime: &container.runtime,
            limits,
            attempt,
            previous,
        };
        Some((
            self.settings.task_hook.clone(),
            hook::request(&subject, &self.settings),
        ))
    }

    /// Take what the task hook answered: set the runtime values it changed,
    /// and log what it had to say. Before a retry the hook may say that there
    /// is to be none: the error of the attempt before is then the task's
    /// (`Err`), as with no retries left.
    pub fn hooked(&mut self, printed: &str) -> Result<(), RunError> {
        let hook = &self.settings.task_hook[0];
        let wrong = |why: String| RunError::runtime(format!("task hook {hook}: {why}"));
        let answer = hook::answer(printed).map_err(wrong)?;
        {
            let mut container = self.container.borrow_mut();
            for (key, value) in &answer.runtime {
                container
                    .runtime
                    .set(key, value)
                    .map_err(|e| wrong(format!("its answer's {e}")))?;
            }
        }
        for (level, message) in answer.log {
            self.logger.log(level, message);
        }
        if !answer.runtime.is_empty() {
            let keys: Vec<String> = answer.runtime.iter().map(|(k, _)| k.clone()).collect();
            self.logger
                .debug(msg!("task hook changed runtime values", keys = keys));
        }
        if let Some(reason) = answer.no_retry
            && let Some(failure) = self.last_failure.take()
        {
            self.logger
                .warning(msg!("task hook: the task is not retried", reason = reason));
            return Err(failure);
        }
        Ok(())
    }

    fn files<'a>(&'a self, logger: &'a Logger, inputs_only: bool) -> TaskFiles<'a> {
        TaskFiles {
            logger,
            container: &self.container,
            inputs_only,
            settings: &self.settings,
            version: self.source.version,
            source_dir: &self.source_dir,
            add_paths: &self.add_paths,
        }
    }

    fn evaluator<'a>(&self, files: &'a TaskFiles<'a>) -> Evaluator<'a> {
        let mut ev = Evaluator::new(self.source.version, files);
        ev.task_outputs = !files.inputs_only;
        ev.check_quant = self.settings.check_quant;
        ev
    }

    /// WDL 1.2: the runtime information `task` (miniwdl's
    /// `build_task_runtime_info_struct`), but for `attempt`.
    fn task_info(&self, limits: HostLimits) -> Vec<(String, Json)> {
        let c = self.container.borrow();
        let rt = &c.runtime;
        let meta = |m: &ugc_wdl_lang::ast::Meta| {
            Json::Object(m.iter().map(|(k, v)| (k.clone(), v.to_json())).collect())
        };
        vec![
            ("name".into(), Json::Str(self.task.name.clone())),
            ("id".into(), Json::Str(self.run_id.clone())),
            (
                "container".into(),
                rt.docker.clone().map_or(Json::Null, Json::Str),
            ),
            (
                "cpu".into(),
                Json::Float(rt.cpu.unwrap_or(limits.cpu.max(1)) as f64),
            ),
            (
                "memory".into(),
                Json::Int(rt.memory_reservation.unwrap_or(limits.mem_bytes.max(1))),
            ),
            ("gpu".into(), Json::Array(Vec::new())),
            ("fpga".into(), Json::Array(Vec::new())),
            ("disks".into(), Json::Object(Vec::new())),
            ("attempt".into(), Json::Int(0)),
            ("end_time".into(), Json::Null),
            ("meta".into(), meta(&self.task.meta)),
            ("parameter_meta".into(), meta(&self.task.parameter_meta)),
        ]
    }

    /// `env` with WDL 1.2's `task` bound, for the current attempt, and in the
    /// output section with the command's exit status.
    fn with_task_info(&self, env: &Env, output_section: bool) -> Result<Env, RunError> {
        if self.task_info.is_empty() {
            return Ok(env.clone());
        }
        let c = self.container.borrow();
        let mut info = self.task_info.clone();
        for (k, v) in info.iter_mut() {
            if k == "attempt" {
                *v = Json::Int(i64::from(c.try_counter) - 1);
            }
        }
        if output_section {
            info.push((
                "return_code".into(),
                Json::Int(c.last_exit_code.unwrap_or(0)),
            ));
        }
        let ty = ugc_wdl_lang::task_runtime_info_type(
            &self.task.meta,
            &self.task.parameter_meta,
            output_section,
        );
        let v = Value::from_json(&ty, &Json::Object(info))
            .map_err(|e| RunError::from_eval(e, &self.doc_pos()))?;
        Ok(env.bind("task".to_string(), v))
    }

    /// Evaluate one declaration and resolve its paths (miniwdl's
    /// `_eval_task_decl`).
    fn eval_decl(
        &self,
        decl: &Decl,
        env: &Env,
        files: &TaskFiles,
        postprocess: &mut dyn FnMut(&Decl, Value) -> Result<Value, RunError>,
    ) -> Result<Value, RunError> {
        let node = format!("decl-{}", decl.name);
        let doc = self.doc_pos();
        let value = match &decl.expr {
            Some(e) => {
                let ev = self.evaluator(files);
                let v = ev
                    .eval(e, env)
                    .map_err(|e| RunError::from_eval(e, &doc).or_job(&node))?;
                match v.coerce(&decl.ty) {
                    Ok(v) => v,
                    Err(e) if e.is_runtime() => {
                        return Err(RunError::from_eval(e, &doc).or_job(&node));
                    }
                    Err(e) => {
                        let mut err = RunError::new(Class::Eval, e.message);
                        err.pos = Some(self.source.pos(decl.pos));
                        return Err(err.with_job(&node));
                    }
                }
            }
            None => Value::null(),
        };
        warn_struct_extra(&self.logger, &decl.name, &value);
        postprocess(decl, value).map_err(|e| e.or_job(&node))
    }

    /// miniwdl's `_eval_task_inputs`.
    fn eval_inputs(&mut self, inputs: &Env) -> Result<(), RunError> {
        let task = self.task.clone();
        // a None input for a declaration with a default (and a non-optional type)
        // gets the default
        let posix_inputs = inputs.filter(|name, v| {
            !(v.is_null()
                && task
                    .interface
                    .input(name)
                    .is_some_and(|d| d.default.is_some() && !d.ty.optional))
        });
        {
            let paths = fspaths(&posix_inputs);
            let mut c = self.container.borrow_mut();
            c.add_paths(paths.iter().map(String::as_str))?;
            // warn about colliding basenames
            let mut counts: Vec<(String, usize)> = Vec::new();
            for p in c.input_container_paths() {
                let b = py::basename(p.trim_end_matches('/')).to_string();
                match counts.iter_mut().find(|(n, _)| *n == b) {
                    Some((_, k)) => *k += 1,
                    None => counts.push((b, 1)),
                }
            }
            let collisions: Vec<String> = counts
                .into_iter()
                .filter(|(_, k)| *k > 1)
                .map(|(b, _)| b)
                .collect();
            if !collisions.is_empty() {
                self.logger.warning(msg!(
                    "mounting input files with colliding basenames in separate container directories",
                    basenames = collisions
                ));
            }
        }
        let container_inputs = {
            let c = self.container.borrow();
            rewrite_env_paths(&posix_inputs, &mut |p, directory| {
                let mut key = p.trim_end_matches('/').to_string();
                if directory {
                    key.push('/');
                }
                Ok(Some(
                    c.input_container_path(&key)
                        .expect("added above")
                        .to_string(),
                ))
            })?
        };
        let mut env: Env = Bindings::new();
        for (name, v) in container_inputs.iter() {
            env = env.bind(name, v.clone());
            self.logger.info(msg!(
                "input",
                name = name,
                value = abbreviated(v.to_json().unwrap_or(Json::Null))
            ));
        }

        // the remaining declarations, in dependency order
        let decls: Vec<&Decl> = task
            .inputs
            .iter()
            .flatten()
            .chain(&task.postinputs)
            .filter(|d| !env.has_binding(&d.name))
            .collect();
        let order = decl_eval_order(&decls);
        let logger = self.logger.clone();
        let files = self.files(&logger, true);
        for i in order {
            let decl = decls[i];
            let v = self.eval_decl(decl, &env, &files, &mut |decl, value| {
                postprocess_decl_paths(decl, value, "task declaration", &mut |v, isdir| {
                    self.resolve_input_decl_path(&decl.name, v, isdir)
                })
            })?;
            self.logger.info(msg!(
                "eval",
                name = decl.name,
                value = abbreviated(v.to_json().unwrap_or(Json::Null))
            ));
            env = env.bind(decl.name.clone(), v);
        }
        self.env = env;
        Ok(())
    }

    /// miniwdl's `_resolve_task_decl_path_into_container`: a path in an input
    /// directory, or a WDL 1.2 path relative to the source, which is mounted in
    /// the container.
    fn resolve_input_decl_path(
        &self,
        decl_name: &str,
        value: &str,
        isdir: bool,
    ) -> Result<DeclPath, RunError> {
        let Some(ans) = self.input_directory_child_path(decl_name, value, isdir)? else {
            return Ok(DeclPath::Missing(shown_path(value, isdir)));
        };
        if ans != value || self.source.version < Version::V1_2 {
            return Ok(DeclPath::Found(ans));
        }
        let desc = format!("task declaration {decl_name}");
        let r =
            resolve_source_relative_path(&self.settings, &self.source_dir, &desc, value, isdir)?;
        if let Some(absent) = r.absent_path {
            self.add_paths.borrow_mut().add(absent.clone(), true);
            return Ok(DeclPath::Missing(absent));
        }
        let Some(source_path) = r.source_path else {
            return Ok(DeclPath::Found(r.value.expect("present")));
        };
        self.add_paths.borrow_mut().add(source_path.clone(), false);
        let mut c = self.container.borrow_mut();
        c.add_paths([source_path.as_str()])?;
        let mapped = c.input_container_path(&source_path).expect("just added");
        Ok(DeclPath::Found(mapped.to_string()))
    }

    /// miniwdl's `_task_decl_input_directory_child_path`: for a path in an input
    /// directory, the path to use, or `None` if it's missing.
    fn input_directory_child_path(
        &self,
        decl_name: &str,
        value: &str,
        isdir: bool,
    ) -> Result<Option<String>, RunError> {
        let mut container_path = value.trim_end_matches('/').to_string();
        if isdir {
            container_path.push('/');
        }
        let c = self.container.borrow();
        let Some(host_path) = c.input_host_path(&container_path)? else {
            return Ok(Some(value.to_string()));
        };
        let host_path = host_path.expect("found");
        if !exists(host_path.trim_end_matches('/')) {
            return Ok(None);
        }
        if if isdir {
            is_dir(&host_path)
        } else {
            is_file(&host_path)
        } {
            return Ok(Some(if isdir {
                container_path
            } else {
                value.to_string()
            }));
        }
        Err(RunError::input(format!(
            "task declaration {decl_name} uses file/directory with the wrong type: {value}"
        )))
    }

    /// miniwdl's `_eval_task_runtime`.
    fn eval_runtime(&mut self, inputs: &Env, limits: HostLimits) -> Result<(), RunError> {
        let mut values: Vec<(String, Value)> = Vec::new();
        let put = |values: &mut Vec<(String, Value)>, k: &str, v: Value| match values
            .iter_mut()
            .find(|(n, _)| n == k)
        {
            Some(slot) => slot.1 = v,
            None => values.push((k.to_string(), v)),
        };
        let mut defaults = self.settings.runtime_defaults.iter().collect::<Vec<_>>();
        if self.run_id.starts_with("download-") {
            defaults.extend(&self.settings.download_runtime_defaults);
        }
        for (k, j) in defaults {
            let v = Value::from_json(&Type::any(), j)
                .map_err(|e| RunError::from_eval(e, &self.doc_pos()))?;
            put(&mut values, k, v);
        }
        {
            let logger = self.logger.clone();
            let files = self.files(&logger, true);
            let ev = self.evaluator(&files);
            for (k, e) in &self.task.runtime {
                let v = ev
                    .eval(e, &self.env)
                    .map_err(|e| RunError::from_eval(e, &self.doc_pos()))?;
                put(&mut values, k, v);
            }
        }
        for (k, v) in inputs.enter_namespace("runtime").iter() {
            put(&mut values, k, v.clone());
        }
        for (k, v) in inputs.enter_namespace("requirements").iter() {
            put(&mut values, k, v.clone());
        }
        if self.source.version >= Version::V1_2 {
            // WDL 1.2's names for these
            for (old, new) in [
                ("return_codes", "returnCodes"),
                ("max_retries", "maxRetries"),
            ] {
                if let Some(i) = values.iter().position(|(k, _)| k == old) {
                    let (_, v) = values.remove(i);
                    put(&mut values, new, v);
                }
            }
        }
        self.logger.debug(Msg_runtime_values(&values));

        let doc = self.doc_pos();
        let mut c = self.container.borrow_mut();
        c.process_runtime(&self.logger, &self.settings, &values, limits, &doc)?;
        let effective = c.runtime.log_fields();
        if !effective.is_empty() {
            self.logger
                .info(super::log::Msg::structured("effective runtime", effective));
        }

        let mut overrides: Vec<(String, String)> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for (name, value) in &self.settings.env {
            match value {
                None => match std::env::var(name) {
                    Ok(v) => overrides.push((name.clone(), v)),
                    Err(_) => skipped.push(name.clone()),
                },
                Some(v) => overrides.push((name.clone(), v.clone())),
            }
        }
        if !skipped.is_empty() {
            self.logger.warning(msg!(
                "skipping pass-through of undefined environment variable(s)",
                names = skipped
            ));
        }
        if self.settings.mount_tmpdir_for(&self.task.name) {
            let tmp = py::join(&c.container_work_dir(), "_miniwdl_tmpdir");
            set_env(&mut overrides, "TMPDIR", tmp);
        }
        if !overrides.is_empty() {
            let names: Vec<String> = overrides.iter().map(|(k, _)| k.clone()).collect();
            self.logger.notice(msg!(
                "overriding environment variables (portability warning)",
                names = names
            ));
            self.logger.debug(super::log::Msg::structured(
                "overriding environment variables (portability warning)",
                overrides
                    .iter()
                    .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                    .collect(),
            ));
            for (k, v) in overrides {
                set_env(&mut c.runtime.env, &k, v);
            }
        }
        // declarations marked `env` (WDL 1.2)
        let task = self.task.clone();
        for decl in task.inputs.iter().flatten().chain(&task.postinputs) {
            if !decl.env {
                continue;
            }
            let v = self.env.resolve(&decl.name).expect("evaluated");
            let text = match &v.data {
                Data::String(s) | Data::File(s) | Data::Directory(s) => s.to_string(),
                _ => v.to_json().unwrap_or(Json::Null).dumps(None),
            };
            set_env(&mut c.runtime.env, &decl.name, text);
        }
        let unused: Vec<String> = values
            .iter()
            .map(|(k, _)| k.clone())
            .filter(|k| !matches!(k.as_str(), "memory" | "docker" | "container"))
            .filter(|k| !c.runtime.contains(k))
            .collect();
        if !unused.is_empty() {
            self.logger
                .warning(msg!("ignored runtime settings", keys = unused));
        }
        Ok(())
    }

    /// miniwdl's `_eval_task_command`.
    fn eval_command(&self) -> Result<String, RunError> {
        let logger = self.logger.clone();
        let files = self.files(&logger, true);
        let env = self.with_task_info(&self.env, false)?;
        let pattern = self.settings.placeholder_regex.clone();
        // the default allows anything
        let check = move |s: &str| {
            pattern == "(.|\\n)*" || ugc_wdl_lang::pyregex::fullmatch(s, &pattern).unwrap_or(false)
        };
        let mut ev = self.evaluator(&files);
        ev.placeholder_check = Some(&check);
        let old_dedent = self.settings.old_command_dedent;
        let ans = ev
            .eval_command(&self.task.command, &env, !old_dedent)
            .map_err(|e| RunError::from_eval(e, &self.doc_pos()))?;
        Ok(if old_dedent {
            strip_leading_whitespace(&ans)
        } else {
            ans
        })
    }

    /// Whether the command is empty, so there's nothing to run.
    pub fn command_is_empty(&self) -> bool {
        self.command.trim_matches(py::is_space).is_empty()
    }

    /// Begin an attempt at running the command, returning the copies to make
    /// of its inputs first, if that's configured (see
    /// [`Container::input_copies`]): once they're made,
    /// [`TaskRun::inputs_copied`]. Then [`TaskRun::ready_attempt`].
    pub fn begin_attempt(&mut self) -> Result<Vec<(String, String)>, RunError> {
        if (self.command_uses_attempt && self.container.borrow().try_counter > 1)
            || (self.command_uses_memory && self.memory_raised)
        {
            self.command = self.eval_command()?;
            self.memory_raised = false;
        }
        self.logger
            .debug(msg!("command", command = py::strip(&self.command)));
        if !self.settings.copy_inputs_for(&self.task.name) {
            return Ok(Vec::new());
        }
        let copies = self.container.borrow().input_copies();
        if copies.is_empty() {
            self.inputs_copied();
        }
        Ok(copies)
    }

    pub fn inputs_copied(&mut self) {
        self.container.borrow_mut().inputs_copied();
    }

    /// The rest of preparing an attempt: create the temporary directory, and
    /// write the `command` file. Returns false if the command is empty, so
    /// that there's nothing to run.
    pub fn ready_attempt(&mut self) -> Result<bool, RunError> {
        if let Some(tmp) = self.host_tmpdir() {
            self.logger
                .debug(msg!("creating task temp directory", TMPDIR = tmp));
            fs::create_dir(&tmp).map_err(at(&tmp))?;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o770));
        }
        self.stderr_offset = 0;
        self.stderr_offset_written = None;
        self.stderr_broken = false;
        if self.command_is_empty() {
            return Ok(false);
        }
        let mut command = self.command.clone();
        let preamble = &self.settings.command_preamble;
        if !py::strip(preamble).is_empty() {
            command = format!("{preamble}\n{command}");
        }
        let command_file = py::join(&self.run_dir, "command");
        fs::write(&command_file, command).map_err(at(&command_file))?;
        Ok(true)
    }

    fn host_tmpdir(&self) -> Option<String> {
        self.settings
            .mount_tmpdir_for(&self.task.name)
            .then(|| py::join(&self.container.borrow().host_work_dir(), "_miniwdl_tmpdir"))
    }

    /// Ask for `multiplier` times the memory for the next attempt (up to
    /// `max`, if positive), after one ran out: returns the memory before and
    /// after, or None if it can't grow (the task asks for no memory, or is at
    /// the maximum already).
    pub fn raise_memory(&mut self, multiplier: f64, max: i64) -> Option<(i64, i64)> {
        let mut c = self.container.borrow_mut();
        let old = c.runtime.memory_reservation?;
        let mut new = (old as f64 * multiplier).ceil() as i64;
        if max > 0 {
            new = new.min(max);
        }
        if new <= old {
            return None;
        }
        c.runtime.memory_reservation = Some(new);
        if c.runtime.memory_limit.is_some() && self.settings.memory_limit_multiplier > 0.0 {
            c.runtime.memory_limit =
                Some((self.settings.memory_limit_multiplier * new as f64) as i64);
        }
        for (k, v) in self.task_info.iter_mut() {
            if k == "memory" {
                *v = Json::Int(new);
            }
        }
        self.memory_raised = true;
        Some((old, new))
    }

    /// Ask for `multiplier` times the wall time (`time_minutes`) for the next
    /// attempt (up to `max` minutes, if positive), after one's job ran out of
    /// it: returns the minutes before and after, or None if they can't grow
    /// (the task has no time limit, or is at the maximum already).
    pub fn raise_time(&mut self, multiplier: f64, max: i64) -> Option<(i64, i64)> {
        let mut c = self.container.borrow_mut();
        let old = c.runtime.slurm.time_minutes?;
        let mut new = (old as f64 * multiplier).ceil() as i64;
        if max > 0 {
            new = new.min(max);
        }
        if new <= old {
            return None;
        }
        c.runtime.slurm.time_minutes = Some(new);
        Some((old, new))
    }

    /// Decide what follows an attempt (miniwdl's `TaskContainer.run` and the
    /// retry logic of `_try_task`).
    ///
    /// Before it, [`TaskRun::after_command`]'s chores are to be done; and
    /// before a retry, the ones this returns, and then [`TaskRun::retry`].
    pub fn end_attempt(&mut self, end: AttemptEnd, terminating: bool) -> Result<Next, RunError> {
        let exn = match end {
            AttemptEnd::Exited(code) => {
                let mut c = self.container.borrow_mut();
                c.last_exit_code = Some(code);
                if c.success_exit_code(code) {
                    return Ok(Next::Succeeded);
                }
                if terminating {
                    RunError::terminated(false)
                } else {
                    RunError::command_failed(code, &c.host_stderr_txt(), &c.host_stdout_txt())
                }
            }
            AttemptEnd::Failed(e) => e,
        };
        let max_retries = self.container.borrow().runtime.max_retries.unwrap_or(0);
        let max_interruptions = self.container.borrow().runtime.preemptible.unwrap_or(0);
        if matches!(exn.class, Class::Interrupted) && self.interruptions < max_interruptions {
            self.logger.error(msg!(
                "interrupted task will be retried",
                error = exn.class_name(),
                message = exn.message,
                prev_interruptions = self.interruptions,
                max_interruptions = max_interruptions
            ));
            self.interruptions += 1;
        } else if !exn.is_terminated()
            // (a failed build of the image was already retried)
            && !matches!(exn.class, Class::Other("BuildError"))
            && self.retries < max_retries
            && !terminating
        {
            self.logger.error(msg!(
                "failed task will be retried",
                error = exn.class_name(),
                message = exn.message,
                prev_retries = self.retries,
                max_retries = max_retries
            ));
            self.retries += 1;
        } else {
            return Err(exn);
        }
        self.last_failure = Some(exn);
        Ok(Next::Retry(Chores {
            delete: self.work_to_delete(false),
            ..Chores::default()
        }))
    }

    /// What there is to do once the command has ended, however it did: delete
    /// the temporary directory, if it has one.
    pub fn after_command(&self) -> Chores {
        let tmp = self.host_tmpdir();
        if let Some(tmp) = &tmp {
            self.logger
                .info(msg!("deleting task temp directory", TMPDIR = tmp));
        }
        Chores {
            remove: tmp,
            ..Chores::default()
        }
    }

    /// Make ready for another attempt, in a new working directory.
    pub fn retry(&mut self) -> Result<(), RunError> {
        Ok(self.container.borrow_mut().reset()?)
    }

    /// Log new complete lines of the command's standard error, at VERBOSE (miniwdl's
    /// `PygtailLogger`).
    /// Keep the lock on the run's log until the process exits, as the
    /// top-level run does (miniwdl's too), instead of until the task has ended.
    pub fn lock_until_exit(&mut self) {
        std::mem::forget(self.lock.take());
    }

    pub fn poll_stderr(&mut self) {
        use std::io::{Read, Seek, SeekFrom};
        if self.stderr_broken || !self.logger.enabled(super::log::Level::Verbose) {
            return;
        }
        let path = self.container.borrow().host_stderr_txt();
        let Ok(mut f) = fs::File::open(&path) else {
            return;
        };
        if f.seek(SeekFrom::Start(self.stderr_offset)).is_err() {
            return;
        }
        // (a part at a time: there may be gigabytes since the last look)
        const AT_ONCE: u64 = 1 << 20;
        let mut buf = Vec::new();
        if (&mut f).take(AT_ONCE).read_to_end(&mut buf).is_err() {
            return;
        }
        let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        // A line that goes on past 4096 characters ends the following, as below,
        // whether or not its end has been written yet (a progress bar redrawn
        // with carriage returns never ends, and would be read again each time).
        if complete == 0 && buf.len() > 4 * 4096 {
            self.logger.warning(msg!(
                "log stream is incomplete",
                filename = path,
                error = "line > 4KB"
            ));
            self.stderr_broken = true;
            return;
        }
        let stderr_logger = self.logger.child("stderr");
        for line in buf[..complete].split_inclusive(|b| *b == b'\n') {
            self.stderr_offset += line.len() as u64;
            let text = String::from_utf8_lossy(line);
            if text.chars().count() > 4096 {
                self.logger.warning(msg!(
                    "log stream is incomplete",
                    filename = path,
                    error = "line > 4KB"
                ));
                self.stderr_broken = true;
                return;
            }
            stderr_logger.verbose(text.trim_end_matches(py::is_space).to_string());
        }
        // where to carry on from, as Pygtail keeps it
        if self.stderr_offset_written != Some(self.stderr_offset)
            && let Ok(meta) = f.metadata()
        {
            use std::os::unix::fs::MetadataExt;
            let offset_file = format!("{path}.offset");
            let _ = fs::write(
                &offset_file,
                format!("{}\n{}\n", meta.ino(), self.stderr_offset),
            );
            self.stderr_offset_written = Some(self.stderr_offset);
        }
    }

    /// Evaluate and link the outputs (the start of the rest of miniwdl's
    /// `run_local_task` after the command succeeds), returning them and what
    /// there is to do in the run directory before [`TaskRun::finish`].
    pub fn collect_outputs(&mut self, cache: &CallCache) -> Result<(Env, Chores), RunError> {
        let outputs = self.eval_outputs()?;
        let (outputs, link_trees) = link_outputs(
            cache,
            &self.logger,
            &outputs,
            &self.run_dir,
            self.settings.output_hardlinks,
            self.settings.use_relative_output_paths,
        )?;
        let chores = Chores {
            remove: None,
            link_trees,
            delete: self.work_to_delete(true),
            open_up: Some(self.run_dir.clone()),
        };
        Ok((outputs, chores))
    }

    /// Write `outputs.json`, and store the outputs in the call cache under
    /// `cache_key`.
    pub fn finish(
        &mut self,
        outputs: Env,
        cache: &CallCache,
        cache_key: &str,
        inputs: &Env,
    ) -> Result<Env, RunError> {
        warn_output_basename_collisions(&self.logger, &outputs);
        write_values_json(
            &outputs,
            &py::join(&self.run_dir, "outputs.json"),
            &self.task.name,
        )?;
        self.logger.notice("done");
        if !self.run_id.starts_with("download-") {
            let add_paths = self.add_paths.borrow().clone();
            cache.put(cache_key, &outputs, &self.run_dir, inputs, &add_paths)?;
        }
        self.close_logs();
        Ok(outputs)
    }

    /// Finish with outputs found in the call cache: link them and write
    /// `outputs.json`, without running anything.
    pub fn finish_cached(&mut self, cache: &CallCache, cached: &Env) -> Result<(), RunError> {
        for decl in &self.task.outputs {
            let v = cached.resolve(&decl.name).expect("checked by the cache");
            let j = v.to_json().unwrap_or(Json::Null);
            self.logger.info(msg!(
                "cached output",
                name = decl.name,
                value = abbreviated(j)
            ));
        }
        let (_, trees) = link_outputs(
            cache,
            &self.logger,
            cached,
            &self.run_dir,
            self.settings.output_hardlinks,
            self.settings.use_relative_output_paths,
        )?;
        self.link_trees(&trees)?;
        write_values_json(
            cached,
            &py::join(&self.run_dir, "outputs.json"),
            &self.task.name,
        )?;
        self.logger.notice("done (cached)");
        self.close_logs();
        Ok(())
    }

    /// Link Directory outputs file by file, here and now.
    fn link_trees(&self, trees: &[(String, String)]) -> Result<(), RunError> {
        for (tree, files) in trees.iter().zip(filework::link_trees(trees)?) {
            if let Some(m) = filework::on_another_file_system(tree, files) {
                self.logger.warning(m);
            }
        }
        Ok(())
    }

    /// miniwdl's `_eval_task_outputs`.
    fn eval_outputs(&mut self) -> Result<Env, RunError> {
        let stdout_file = py::join(&self.run_dir, "stdout.txt");
        if fs::metadata(&stdout_file).is_ok_and(|m| m.len() > 0)
            && !self.run_id.starts_with("download-")
        {
            let mut used = false;
            for d in &self.task.outputs {
                if let Some(e) = &d.expr {
                    visit_expr(e, &mut |e| {
                        if let ExprKind::Apply { function, .. } = &e.kind
                            && function == "stdout"
                        {
                            used = true;
                        }
                    });
                }
            }
            if !used {
                self.logger.info(msg!(
                    "command stdout unused; consider output `File cmd_out = stdout()` \
                     or redirect command to stderr log >&2",
                    stdout_file = stdout_file
                ));
            }
        }
        let task = self.task.clone();
        let logger = self.logger.clone();
        let files = self.files(&logger, false);
        let mut env = self.with_task_info(&self.env, true)?;
        let mut outputs: Env = Bindings::new();
        let decls: Vec<&Decl> = task.outputs.iter().collect();
        for i in decl_eval_order(&decls) {
            let decl = decls[i];
            let v = self.eval_decl(decl, &env, &files, &mut |decl, value| {
                self.logger.info(msg!(
                    "output",
                    name = decl.name,
                    value = abbreviated(value.to_json().unwrap_or(Json::Null))
                ));
                postprocess_decl_paths(decl, value, "task output", &mut |v, isdir| {
                    self.resolve_output_path(&decl.name, v, isdir)
                })
            })?;
            env = env.bind(decl.name.clone(), v.clone());
            let node = format!("decl-{}", decl.name);
            let v = rewrite_value_paths(&v, &mut |p, isdir| {
                self.output_host_path(&decl.name, p, isdir).map(Some)
            })
            .map_err(|e| e.or_job(&node))?;
            outputs = outputs.bind(decl.name.clone(), v);
        }
        Ok(outputs)
    }

    /// miniwdl's `_resolve_task_output_decl_path`: the path, unless it's missing.
    fn resolve_output_path(
        &self,
        name: &str,
        value: &str,
        isdir: bool,
    ) -> Result<DeclPath, RunError> {
        Ok(match self.output_missing_path(name, value, isdir)? {
            Some(p) => DeclPath::Found(p),
            None => DeclPath::Missing(shown_path(value, isdir)),
        })
    }

    /// miniwdl's `_task_output_missing_path`: the path, or `None` if it's missing.
    fn output_missing_path(
        &self,
        name: &str,
        value: &str,
        isdir: bool,
    ) -> Result<Option<String>, RunError> {
        let c = self.container.borrow();
        if isdir {
            let mut cp = value.to_string();
            if !cp.ends_with('/') {
                cp.push('/');
            }
            if c.host_path(&cp, false)?.is_some() {
                return Ok(Some(value.to_string()));
            }
            let file_path = value.trim_end_matches('/');
            if !file_path.is_empty() && c.host_path(file_path, false)?.is_some() {
                return Err(RunError::output(format!(
                    "Directory task output {name} is not a directory: {value}"
                )));
            }
            return Ok(None);
        }
        if c.host_path(value, false)?.is_some() {
            return Ok(Some(value.to_string()));
        }
        if c.host_path(&format!("{value}/"), false)?.is_some() {
            return Err(RunError::output(format!(
                "File task output {name} is not a file: {value}"
            )));
        }
        Ok(None)
    }

    /// miniwdl's `_task_output_host_path`.
    fn output_host_path(&self, name: &str, value: &str, isdir: bool) -> Result<String, RunError> {
        let mut cp = value.to_string();
        if isdir && !cp.ends_with('/') {
            cp.push('/');
        }
        let c = self.container.borrow();
        let mut host = c.host_path(&cp, false)?.expect("checked to exist");
        if isdir {
            if host.ends_with('/') {
                host.pop();
            }
            check_directory(&host, name)?;
            self.logger
                .debug(msg!("output dir", container = cp, host = host));
        } else {
            self.logger
                .debug(msg!("output file", container = cp, host = host));
        }
        Ok(host)
    }

    /// What `[file_io] delete_work` has deleted after an attempt, if anything.
    fn work_to_delete(&self, success: bool) -> Option<Vec<String>> {
        let opt = self.settings.delete_work.as_str();
        if !(opt == "always" || (success && opt == "success") || (!success && opt == "failure")) {
            return None;
        }
        if success && !self.settings.output_hardlinks {
            self.logger.warning(
                "ignoring configuration [file_io] delete_work because it requires also output_hardlinks = true",
            );
            return None;
        }
        Some(self.container.borrow().work_artifacts(!success))
    }

    fn delete_work(&self, success: bool) {
        let Some(paths) = self.work_to_delete(success) else {
            return;
        };
        match delete_artifacts(paths) {
            Ok(deleted) if deleted.is_empty() => {}
            Ok(deleted) => self
                .logger
                .info(msg!("deleted task work artifacts", artifacts = deleted)),
            Err(e) => self
                .logger
                .error(msg!("delete_work also failed", exception = e.to_string())),
        }
    }

    /// Log the failure, write `error.json`, and return the `RunFailed` error for
    /// the caller.
    pub fn fail(&mut self, exn: RunError) -> RunError {
        let (wrapper, _) = self.fail_with_chores(exn);
        if self.container.borrow().host_dir == self.run_dir {
            self.delete_work(false);
        }
        self.close_logs();
        wrapper
    }

    /// As [`TaskRun::fail`], leaving the deleting it would do to the caller,
    /// as chores to do before [`TaskRun::failed`].
    pub fn fail_with_chores(&mut self, exn: RunError) -> (RunError, Chores) {
        let wrapper = RunError::run_failed(self.exe(), &self.run_id, &self.run_dir, exn.clone());
        let mut fields = vec![("dir".to_string(), Json::Str(self.run_dir.clone()))];
        fields.extend(exn.json());
        let logmsg = super::log::Msg::structured(wrapper.message.clone(), fields);
        if exn.is_quiet() {
            self.logger.debug(logmsg);
        } else {
            self.logger.error(logmsg);
        }
        let error_json = Json::Object(wrapper.json()).dumps(Some(2));
        if let Err(e) = write_atomic(&error_json, &py::join(&self.run_dir, "error.json"), "\n") {
            self.logger.critical(msg!(
                "failed to write error.json",
                dir = self.run_dir,
                message = e.to_string()
            ));
        }
        let mut chores = Chores::default();
        if self.container.borrow().host_dir == self.run_dir {
            chores.delete = self.work_to_delete(false);
        }
        (wrapper, chores)
    }

    /// The task has failed, and its chores are done.
    pub fn failed(&mut self) {
        self.close_logs();
    }

    fn close_logs(&mut self) {
        for f in self.log_files.drain(..) {
            self.logger.hub().close(f);
        }
    }
}

/// Set an environment variable in an ordered list.
fn set_env(env: &mut Vec<(String, String)>, k: &str, v: String) {
    match env.iter_mut().find(|(n, _)| n == k) {
        Some(slot) => slot.1 = v,
        None => env.push((k.to_string(), v)),
    }
}

/// The "runtime values" debug message: each value's text.
#[allow(non_snake_case)]
fn Msg_runtime_values(values: &[(String, Value)]) -> super::log::Msg {
    super::log::Msg::structured(
        "runtime values",
        values
            .iter()
            .map(|(k, v)| (k.clone(), Json::Str(v.py_str())))
            .collect(),
    )
}

/// Whether a WDL 1.2 command uses `task.<member>`: `attempt`, so that it's
/// evaluated again for each attempt (miniwdl's
/// `_task_command_uses_task_attempt`), or `memory`, which a retry after
/// running out of memory can raise.
fn command_uses_task(command: &Command, member: &str) -> bool {
    let dotted = format!("task.{member}");
    let mut uses = false;
    for part in &command.parts {
        if let StringPart::Placeholder(p) = part {
            visit_expr(&p.expr, &mut |e| match &e.kind {
                ExprKind::Get { base, member: m } if m == member => {
                    if matches!(&base.kind, ExprKind::Ident { name, .. } if name == "task") {
                        uses = true;
                    }
                }
                ExprKind::Ident { name, .. } if *name == dotted => uses = true,
                _ => {}
            });
        }
    }
    uses
}

/// The order to evaluate declarations in: each after those it refers to, and
/// otherwise in the order written.
pub fn decl_eval_order(decls: &[&Decl]) -> Vec<usize> {
    let index: HashMap<usize, usize> = decls.iter().enumerate().map(|(i, d)| (d.id, i)).collect();
    let deps: Vec<Vec<usize>> = decls
        .iter()
        .map(|d| {
            let mut v = Vec::new();
            if let Some(e) = &d.expr {
                for r in expr_referees(e) {
                    if !r.call
                        && let Some(&j) = index.get(&r.id)
                        && !v.contains(&j)
                    {
                        v.push(j);
                    }
                }
            }
            v
        })
        .collect();
    let mut done = vec![false; decls.len()];
    let mut order = Vec::with_capacity(decls.len());
    while order.len() < decls.len() {
        let next = (0..decls.len()).find(|&i| !done[i] && deps[i].iter().all(|&j| done[j]));
        match next {
            Some(i) => {
                done[i] = true;
                order.push(i);
            }
            // cycles were rejected by the type checker
            None => break,
        }
    }
    order
}

/// What a declaration's File or Directory path resolves to.
enum DeclPath {
    Found(String),
    /// Missing: the path to name if that's an error.
    Missing(String),
}

/// A File or Directory path as miniwdl shows it (`_task_decl_path_value`).
fn shown_path(value: &str, isdir: bool) -> String {
    let mut shown = value.trim_end_matches('/').to_string();
    if isdir {
        shown.push('/');
    }
    shown
}

/// Replace missing File and Directory paths with `None`, then coerce the value
/// to the declared type (miniwdl's `_postprocess_task_decl_paths`).
fn postprocess_decl_paths(
    decl: &Decl,
    value: Value,
    what: &str,
    resolve: &mut dyn FnMut(&str, bool) -> Result<DeclPath, RunError>,
) -> Result<Value, RunError> {
    let mut first_missing: Option<RunError> = None;
    let value = rewrite_value_paths(&value, &mut |p, isdir| match resolve(p, isdir)? {
        DeclPath::Found(p) => Ok(Some(p)),
        DeclPath::Missing(shown) => {
            if first_missing.is_none() {
                let message = format!(
                    "File/Directory path not found in {what} {}: {shown}",
                    decl.name
                );
                first_missing = Some(if what == "task output" {
                    RunError::output(message)
                } else {
                    RunError::input(message)
                });
            }
            Ok(None)
        }
    })?;
    match value.coerce(&decl.ty) {
        Ok(v) => Ok(v),
        Err(e) if e.kind == EvalErrorKind::FileNotFound => {
            Err(first_missing.unwrap_or_else(|| {
                RunError::input(format!(
                    "File/Directory path not found in {what} {}",
                    decl.name
                ))
            }))
        }
        Err(e) => Err(RunError::from_eval(
            e,
            &SourcePos {
                uri: String::new(),
                abspath: String::new(),
                line: 0,
                column: 0,
            },
        )),
    }
}

/// Check that the links in an output directory are relative and stay inside it
/// (miniwdl's `_check_directory`).
fn check_directory(host_path: &str, name: &str) -> Result<(), RunError> {
    if !is_dir(host_path) {
        return Err(RunError::output(format!(
            "Directory task output {name} is not a directory: {host_path}"
        )));
    }
    for entry in walk(host_path)? {
        for path in entry.file_paths() {
            if path.is_symlink() {
                let target = fs::read_link(&path).map_err(at(&path.to_string_lossy()))?;
                if !path.exists() || target.is_absolute() || !really_within(&path, host_path) {
                    return Err(RunError::output(format!(
                        "Directory in output {name} contains unusable symlink"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Values of a task's outputs as `values_to_json` gives them, for logs.
pub fn outputs_json(outputs: &Env) -> Json {
    values_to_json(outputs, "").unwrap_or(Json::Null)
}

/// Whether a value is a File or Directory that a download would provide.
pub fn is_uri_value(v: &Value) -> bool {
    matches!(&v.data, Data::File(p) if downloadable(p, false))
        || matches!(&v.data, Data::Directory(p) if downloadable(p, true))
}
