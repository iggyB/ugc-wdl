//! `ugc-wdl run`: run a workflow or task, as `miniwdl run` does: the same
//! inputs (JSON and `key=value`), configuration overrides, run directory,
//! output JSON on standard output, error reporting and exit status.

use std::io::{IsTerminal, Read};
use std::process::ExitCode;
use std::rc::Rc;

use ugc_wdl_core::config::{Config, Env as ConfigEnv};
use ugc_wdl_core::msg;
use ugc_wdl_core::runtime::backend::Backend;
use ugc_wdl_core::runtime::backend::BackendKind;
use ugc_wdl_core::runtime::backend::docker::Docker;
use ugc_wdl_core::runtime::backend::local::Local;
use ugc_wdl_core::runtime::backend::podman::CliContainer;
use ugc_wdl_core::runtime::backend::singularity::Singularity;
use ugc_wdl_core::runtime::backend::slurm::Slurm;
use ugc_wdl_core::runtime::cache::CallCache;
use ugc_wdl_core::runtime::driver::{Driver, Target};
use ugc_wdl_core::runtime::error::{Class, RunError};
use ugc_wdl_core::runtime::fs::{is_dir, is_file, really_within, walk, write_atomic};
use ugc_wdl_core::runtime::log::{Hub, Level, Logger, Msg};
use ugc_wdl_core::runtime::settings::{Settings, ordered_dict};
use ugc_wdl_core::runtime::stdlib::downloadable;
use ugc_wdl_core::runtime::values::{
    dumps_sorted, parse_byte_size, rewrite_env_paths, values_to_json,
};
use ugc_wdl_core::runtime::workflow::Sources;
use ugc_wdl_core::runtime::yaml_inputs::values_from_yaml;
use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::typed::{Document, InputDecl, Interface, Task, Workflow};
use ugc_wdl_lang::types::{Kind, Type};
use ugc_wdl_lang::value::{Data, Value};
use ugc_wdl_lang::{LoadError, LoadOptions, Pos, py};

use crate::background;
use crate::check::Report;
use crate::cli::RunArgs;
use crate::report;

/// The workflow or task to run.
#[derive(Clone, Copy)]
pub(crate) enum Exe<'a> {
    Task(&'a Rc<Task>),
    Workflow(&'a Workflow),
}

impl Exe<'_> {
    pub(crate) fn name(&self) -> &str {
        match self {
            Exe::Task(t) => &t.name,
            Exe::Workflow(w) => &w.name,
        }
    }

    pub(crate) fn interface(&self) -> &Interface {
        match self {
            Exe::Task(t) => &t.interface,
            Exe::Workflow(w) => &w.interface,
        }
    }
}

/// An error before the run starts, and whether to show the inputs help.
pub(crate) struct Stop {
    pub error: RunError,
    pub help: bool,
}

impl From<RunError> for Stop {
    fn from(error: RunError) -> Stop {
        Stop { error, help: false }
    }
}

fn input_error(message: impl Into<String>, help: bool) -> Stop {
    Stop {
        error: RunError::input(message),
        help,
    }
}

pub(crate) fn truthy(s: &str) -> bool {
    matches!(
        s.trim().to_lowercase().as_str(),
        "t" | "y" | "1" | "true" | "yes"
    )
}

pub fn run(args: &RunArgs) -> ExitCode {
    if args.tui {
        return run_in_background(args);
    }
    let until_the_run = crate::zip::exit_cleanly_on_signals();
    let level = if args.language.debug {
        Level::Debug
    } else if args.verbose > 0 {
        Level::Verbose
    } else {
        Level::Notice
    };
    let log_json =
        args.log_json || std::env::var("MINIWDL__LOGGING__JSON").is_ok_and(|v| truthy(&v));
    let no_color = args.no_color || std::env::var_os("NO_COLOR").is_some();
    let hub = Hub::new(level, log_json, no_color);
    let logger = hub.logger("miniwdl-run");
    if let Some(f) = &args.stderr_file
        && let Err(e) = hub.logger("").add_file(&f.to_string_lossy(), log_json)
    {
        eprintln!("{}", py::os_error(&e, &f.to_string_lossy()));
        return ExitCode::from(1);
    }

    // configuration
    let config = match load_config(args, log_json) {
        Ok(c) => c,
        Err(e) => {
            logger.error(e);
            return ExitCode::from(2);
        }
    };
    let mut settings = match Settings::load(&config) {
        Ok(s) => s,
        Err(e) => {
            logger.error(e.to_string());
            return ExitCode::from(2);
        }
    };
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 && !currently_in_container() {
        logger.warning("running as root is usually avoidable (see miniwdl docs)");
    }
    if !settings.env.is_empty() {
        logger.warning(
            "--env is a non-standard side channel; relying on it is probably not portable",
        );
    }
    let run_dir = args.dir.as_ref().map(|d| d.to_string_lossy().into_owned());
    let where_ = run_dir.clone().unwrap_or_else(py::getcwd);
    if !py::path_really_within(&where_, &settings.root) {
        logger.error(msg!(
            "working directory or --dir must be within the configured `file_io.root' directory",
            dir = where_,
            root = settings.root.clone()
        ));
        return ExitCode::from(2);
    }
    let cache_dir = config.get("download_cache", "dir").unwrap_or_default();
    if (settings.download_cache_get || settings.download_cache_put)
        && cache_dir.starts_with('/')
        && !py::path_really_within(&cache_dir, &settings.root)
    {
        logger.error(msg!(
            "configuration error: 'download_cache.dir' must be within the `file_io.root' directory",
            dir = cache_dir,
            root = settings.root.clone()
        ));
        return ExitCode::from(2);
    }

    // a source zip
    let source = match crate::zip::unpack_source_zip(&logger, &args.uri, &settings.root) {
        Ok(source) => source,
        Err(e) => {
            eprintln!("{}: {}", e.class, e.message);
            return ExitCode::from(1);
        }
    };
    let mut input_file = args.input.clone().filter(|i| !i.is_empty());
    if let Some(zip_input) = &source.input_file {
        if input_file.is_some() {
            logger.warning("specified --input file replacing source zip's");
        } else {
            input_file = Some(zip_input.clone());
        }
    }

    // the document and inputs
    let options = LoadOptions {
        path: args
            .language
            .path
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        check_quant: !args.language.no_quant_check,
        no_outside_imports: args.language.no_outside_imports,
        ..LoadOptions::default()
    };
    settings.check_quant = options.check_quant;
    let doc = match ugc_wdl_lang::load(&source.main_wdl, &options) {
        Ok(doc) => doc,
        Err(e) => {
            standard_output(&load_error_json(&e), args, log_json, true);
            let mut report = Report::default();
            let status = report.top_level(&e, options.check_quant, false);
            eprint!("{}", report.text);
            return ExitCode::from(status);
        }
    };
    let sources = Sources::new(&doc);
    let root = if settings.copy_input_files {
        "/".to_string()
    } else {
        settings.root.clone()
    };
    let input_args = InputArgs {
        task: args.task.as_deref(),
        input: input_file.as_deref(),
        inputs: &args.inputs,
        empty: &args.empty,
        none: &args.none,
        check_required: true,
    };
    let (exe, inputs, input_json) = match runner_input(&doc, &input_args, Some(&root)) {
        Ok(x) => x,
        Err(stop) => {
            if stop.help
                && let Ok(exe) = runner_exe(&doc, args.task.as_deref())
            {
                runner_input_help(&sources, exe);
            }
            standard_output(&Json::Object(stop.error.json()), args, log_json, true);
            return input_failure(&stop.error);
        }
    };
    if args.json {
        println!(
            "{}",
            input_json.dumps(if log_json { None } else { Some(2) })
        );
        return ExitCode::SUCCESS;
    }

    let backend = match backend(&settings, &logger) {
        Ok(b) => b,
        Err(status) => return status,
    };
    if let Some(format) = &args.dry_run {
        print!("{}", crate::plan::plan(&doc, exe, format));
        logger.notice(msg!(
            "dry run: the configuration, document and inputs check out; nothing was run",
            backend = settings.backend.name()
        ));
        return ExitCode::SUCCESS;
    }
    let rerun = format!(
        "pushd {} && ugc-wdl {}; popd",
        shell_quote(&py::getcwd()),
        std::env::args()
            .skip(1)
            .map(|a| shell_quote(&a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let target = match exe {
        Exe::Task(t) => Target::Task(t),
        Exe::Workflow(w) => Target::Workflow(w),
    };
    let cache = match CallCache::new(&settings, &logger) {
        Ok(cache) => cache,
        Err(e) => {
            logger.error(e.message.clone());
            return ExitCode::from(1);
        }
    };
    let mut driver = Driver::new(
        Rc::new(settings),
        hub.logger("wdl"),
        &sources,
        backend,
        cache,
    );
    let info = run_info(&config, args, exe);
    let background_log = std::env::var(background::LOG_ENV).ok();
    driver.on_started(move |dir| {
        // for viewers such as `ugc-wdl tui`
        let _ = write_atomic(&info.dumps(Some(2)), &py::join(dir, ".ugc/run.json"), "\n");
        if let Some(log) = &background_log {
            background::hand_off(log, dir);
        }
    });
    drop(until_the_run);
    let outcome = driver.run(target, &inputs, run_dir.as_deref());

    let status = match &outcome.result {
        Ok(outputs) => {
            let outputs = values_to_json(outputs, exe.name()).unwrap_or(Json::Null);
            let dir = outcome.run_dir.clone().map_or(Json::Null, Json::Str);
            let content = Json::Object(vec![("outputs".into(), outputs), ("dir".into(), dir)]);
            standard_output(&content, args, log_json, false);
            ExitCode::SUCCESS
        }
        Err(e) => {
            standard_output(&Json::Object(e.json()), args, log_json, true);
            report_failure(&logger, e, args)
        }
    };
    let top_dir = match &outcome.result {
        Err(e) if e.run_dir().is_some() => e.run_dir().map(str::to_string),
        _ => outcome.run_dir.clone(),
    };
    if let Some(dir) = top_dir {
        if let Err(e) = write_atomic(&rerun, &py::join(&dir, "rerun"), "\n") {
            logger.warning(msg!("couldn't write rerun", message = e.to_string()));
        }
        if let Err(e) = copy_source(&doc, &py::join(&dir, "wdl")) {
            logger.warning(msg!(
                "couldn't copy the WDL source",
                message = e.to_string()
            ));
        }
        if args.report {
            let top = outcome.run_dir.as_deref().unwrap_or(&dir);
            match report::write(top, None, None) {
                Ok((html, _)) => logger.notice(msg!("report written", path = html)),
                Err(e) => logger.warning(msg!("couldn't write the report", message = e)),
            }
        }
    }
    status
}

/// The configured container backend, or the exit status after logging why
/// it can't be used.
pub(crate) fn backend(settings: &Settings, logger: &Logger) -> Result<Box<dyn Backend>, ExitCode> {
    Ok(match settings.backend {
        BackendKind::Local => Box::new(Local::new()),
        BackendKind::Docker => match Docker::new() {
            Ok(d) => Box::new(d),
            Err(e) => {
                logger.error(msg!("couldn't use Docker", message = e.message));
                return Err(ExitCode::from(2));
            }
        },
        BackendKind::Podman => Box::new(CliContainer::podman(settings)),
        BackendKind::Udocker => Box::new(CliContainer::udocker(settings)),
        BackendKind::Singularity => Box::new(Singularity::new(settings)),
        BackendKind::SlurmSingularity | BackendKind::SlurmLocal => Box::new(Slurm::new(settings)),
    })
}

#[cfg(feature = "tui")]
fn run_in_background(args: &RunArgs) -> ExitCode {
    background::run_in_background(args)
}

#[cfg(not(feature = "tui"))]
fn run_in_background(_: &RunArgs) -> ExitCode {
    eprintln!("ugc-wdl run: this build has no TUI (built without the `tui` feature)");
    ExitCode::from(2)
}

/// Log why the run failed, returning the exit status (miniwdl's `runner`).
fn report_failure(logger: &Logger, e: &RunError, args: &RunArgs) -> ExitCode {
    let mut rundir: Option<&str> = None;
    let mut from_rundir: Option<&str> = None;
    let mut exn = e;
    while let Class::RunFailed { run_dir, .. } = &exn.class {
        rundir = rundir.or(Some(run_dir));
        from_rundir = Some(run_dir);
        match &exn.cause {
            Some(c) => exn = c,
            None => break,
        }
    }
    let mut status: u8 = 2;
    if let Class::CommandFailed { exit_status, .. } = exn.class {
        if exit_status != 0 {
            status = (exit_status & 0xff) as u8;
        }
        if args.verbose == 0 && !args.language.debug {
            logger.notice("run with --verbose to include task standard error streams in this log");
        }
    }
    let mut info = exn.json();
    if let Some(d) = rundir {
        info.push(("dir".into(), Json::Str(d.to_string())));
    }
    if let Some(f) = from_rundir.filter(|f| Some(*f) != rundir) {
        info.push(("from_dir".into(), Json::Str(f.to_string())));
    }
    let mut message = exn.message.clone();
    if let Some(i) = info.iter().position(|(k, _)| k == "message")
        && let (_, Json::Str(m)) = info.remove(i)
    {
        message = m;
    }
    logger.error(Msg::structured(message, info));
    ExitCode::from(status)
}

/// What viewers of the run want to know beyond its event stream: how it was
/// started, and its effective configuration with where each value came from.
fn run_info(config: &Config, args: &RunArgs, exe: Exe) -> Json {
    let s = |v: &str| Json::Str(v.to_string());
    let options = config.effective_options().unwrap_or_default();
    let options = options
        .into_iter()
        .map(|o| {
            Json::Object(vec![
                ("section".into(), s(&o.section)),
                ("key".into(), s(&o.key)),
                ("value".into(), s(&o.value)),
                ("source".into(), s(&o.source)),
                (
                    "replaced".into(),
                    o.replaced.as_deref().map_or(Json::Null, s),
                ),
            ])
        })
        .collect();
    Json::Object(vec![
        (
            "argv".into(),
            Json::Array(std::env::args().map(|a| s(&a)).collect()),
        ),
        ("cwd".into(), s(&py::getcwd())),
        (
            "source".into(),
            s(&if args.uri.contains("://") {
                args.uri.clone()
            } else {
                py::abspath(&args.uri)
            }),
        ),
        ("name".into(), s(exe.name())),
        ("task".into(), Json::Bool(matches!(exe, Exe::Task(_)))),
        (
            "cfg_file".into(),
            config
                .cfg_filename
                .as_ref()
                .map_or(Json::Null, |p| s(&py::abspath(&p.display().to_string()))),
        ),
        ("config".into(), Json::Array(options)),
    ])
}

fn load_config(args: &RunArgs, log_json: bool) -> Result<Config, String> {
    if let Some(cfg) = &args.cfg
        && !cfg.is_file()
    {
        return Err("--cfg file not found".into());
    }
    let mut config =
        Config::load(args.cfg.as_deref(), ConfigEnv::from_process()).map_err(|e| e.to_string())?;
    let bool_str = |b: bool| if b { "true" } else { "false" };
    config.set_override("logging", "json", bool_str(log_json));
    if let Some(n) = args.max_tasks {
        config.set_override("scheduler", "task_concurrency", n.to_string());
    }
    if args.copy_input_files {
        config.set_override("file_io", "copy_input_files", "true");
    }
    if !args.copy_input_files_for.is_empty() {
        let list = Json::Array(
            args.copy_input_files_for
                .iter()
                .map(|t| Json::Str(t.clone()))
                .collect(),
        );
        config.set_override("file_io", "copy_input_files_for", list.dumps(None));
    }
    if args.as_me {
        config.set_override("task_runtime", "as_user", "true");
    }
    if let Some(defaults) = &args.runtime_defaults {
        let text = if defaults.trim_start().starts_with('{') {
            defaults.clone()
        } else {
            std::fs::read_to_string(defaults).map_err(|e| py::os_error(&e, defaults))?
        };
        Json::loads(&text).map_err(|e| format!("--runtime-defaults: {e}"))?;
        config.set_override("task_runtime", "defaults", text);
    }
    if let Some(n) = args.runtime_cpu_max {
        config.set_override("task_runtime", "cpu_max", n.to_string());
    }
    if !args.env.is_empty() {
        let mut env = ordered_dict(&config, "task_runtime", "env").map_err(|e| e.to_string())?;
        for item in &args.env {
            let (name, value) = match item.find('=') {
                Some(0) => return Err(format!("invalid --env argument: {item}")),
                Some(i) => (&item[..i], Json::Str(item[i + 1..].to_string())),
                None => (item.as_str(), Json::Null),
            };
            match env.iter_mut().find(|(k, _)| k == name) {
                Some(slot) => slot.1 = value,
                None => env.push((name.to_string(), value)),
            }
        }
        config.set_override("task_runtime", "env", Json::Object(env).dumps(None));
    }
    if let Some(m) = &args.runtime_memory_max {
        let bytes = if m.trim() == "-1" {
            -1
        } else {
            parse_byte_size(m).ok_or_else(|| format!("invalid byte size: {m}"))?
        };
        config.set_override("task_runtime", "memory_max", bytes.to_string());
    }
    if args.no_cache {
        config.set_override("download_cache", "get", "false");
        config.set_override("call_cache", "get", "false");
    }
    Ok(config)
}

/// miniwdl's `currently_in_container`.
fn currently_in_container() -> bool {
    std::fs::read_to_string(format!("/proc/{}/mounts", std::process::id()))
        .is_ok_and(|m| m.contains(" / overlay"))
}

/// Print the output or error JSON as requested (miniwdl's
/// `runner_standard_output`).
fn standard_output(content: &Json, args: &RunArgs, log_json: bool, error: bool) {
    if !(args.error_json || args.output.is_some() || !error) {
        return;
    }
    let text = dumps_sorted(content, if log_json { None } else { Some(2) });
    match &args.output {
        Some(f) => {
            if let Err(e) = write_atomic(&text, &f.to_string_lossy(), "\n") {
                eprintln!("{}", py::os_error(&e, &f.to_string_lossy()));
            }
        }
        None => println!("{text}"),
    }
}

/// miniwdl's `error_json` for a document that didn't load.
fn load_error_json(e: &LoadError) -> Json {
    let pos = |abspath: &str, pos: Pos| {
        Json::Object(vec![
            ("source".into(), Json::Str(abspath.to_string())),
            ("line".into(), Json::Int(pos.line.into())),
            ("column".into(), Json::Int(pos.column.into())),
        ])
    };
    let (class, message, pos) = match e {
        LoadError::Invalid(inv) if inv.errors.len() == 1 => {
            let error = &inv.errors[0];
            (
                error.kind.name(),
                error.message.clone(),
                Some(pos(&inv.abspath, error.pos)),
            )
        }
        LoadError::Invalid(_) => ("MultipleValidationErrors", String::new(), None),
        LoadError::Import(imp) => (
            "ImportError",
            imp.message(),
            Some(pos(&imp.abspath, imp.pos)),
        ),
        LoadError::NotFound(uri) => (
            "FileNotFoundError",
            ugc_wdl_lang::not_found_message(uri),
            None,
        ),
        LoadError::Download(e) => (e.class, e.message.clone(), None),
        LoadError::Other(message) => {
            let class = if message.starts_with("denied import") {
                "PermissionError"
            } else {
                "OSError"
            };
            (class, message.clone(), None)
        }
    };
    let mut info = vec![("error".to_string(), Json::Str(class.to_string()))];
    if !message.is_empty() {
        info.push(("message".into(), Json::Str(message)));
    }
    if let Some(pos) = pos {
        info.push(("pos".into(), pos));
    }
    Json::Object(info)
}

/// Print an input error and exit with status 2 (miniwdl's `die`).
/// Stop for an error checking the inputs as miniwdl does: with the message of
/// an InputError (by [`die`]), or of the Python exception it doesn't catch.
pub(crate) fn input_failure(e: &RunError) -> ExitCode {
    if matches!(e.class, Class::Input) {
        die(&e.message);
    }
    if matches!(e.class, Class::Other("FileNotFoundError")) {
        // (miniwdl's main reports these, as for a missing WDL file)
        eprintln!("{}", e.message);
        return ExitCode::from(2);
    }
    eprintln!("{}: {}", e.class_name(), e.message);
    ExitCode::from(1)
}

pub(crate) fn die(message: &str) -> ! {
    let text = py::wrap(message, 100).join("\n");
    if std::io::stderr().is_terminal() {
        eprintln!("\n\x1b[1;91m{text}\x1b[0m\n");
    } else {
        eprintln!("\n{text}\n");
    }
    crate::zip::remove_temp_dirs();
    std::process::exit(2);
}

/// Python's `shlex.quote`.
fn shell_quote(s: &str) -> String {
    ugc_wdl_core::runtime::backend::shell_quote(s)
}

/// The workflow or task to run (miniwdl's `runner_exe`).
pub(crate) fn runner_exe<'a>(doc: &'a Document, task: Option<&str>) -> Result<Exe<'a>, RunError> {
    if let Some(name) = task {
        return doc
            .tasks
            .iter()
            .find(|t| t.name == name)
            .map(Exe::Task)
            .ok_or_else(|| RunError::input(format!("no such task {name} in document")));
    }
    if let Some(w) = &doc.workflow {
        return Ok(Exe::Workflow(w));
    }
    match doc.tasks.len() {
        1 => Ok(Exe::Task(&doc.tasks[0])),
        0 => Err(RunError::input("Empty WDL document")),
        _ => Err(RunError::input(
            "specify --task for WDL document with multiple tasks and no workflow",
        )),
    }
}

/// What [`runner_input`] takes from the command line.
#[derive(Default)]
pub(crate) struct InputArgs<'a> {
    pub task: Option<&'a str>,
    /// The `--input` JSON or file
    pub input: Option<&'a str>,
    /// `name=value` pairs
    pub inputs: &'a [String],
    pub empty: &'a [String],
    pub none: &'a [String],
    pub check_required: bool,
}

/// Check the inputs and gather them, with their Cromwell-style JSON (miniwdl's
/// `runner_input`). File and Directory inputs must be within `root`, or with no
/// `root`, are taken as they are (as by `zip`, where miniwdl says any path is
/// downloadable).
pub(crate) fn runner_input<'a>(
    doc: &'a Document,
    args: &InputArgs,
    root: Option<&str>,
) -> Result<(Exe<'a>, Env, Json), Stop> {
    let exe = runner_exe(doc, args.task)?;
    let available = &exe.interface().available_inputs;
    let lookup = |name: &str| available.iter().find(|(n, _)| n == name).map(|(_, d)| d);
    let mut env = input_json_file(available, exe.name(), args.input, root)?;
    let mut json_keys: Vec<String> = env.iter().map(|(n, _)| n.to_string()).collect();

    for name in args.empty {
        let Some(decl) = lookup(name) else {
            return Err(input_error(
                format!("No such input to {}: {name}", exe.name()),
                true,
            ));
        };
        match &decl.ty.kind {
            Kind::Array { item, nonempty } => {
                if *nonempty {
                    return Err(input_error(
                        format!("Cannot set input {} {name} to empty array", decl.ty),
                        false,
                    ));
                }
                env = env.bind(name.clone(), Value::array((**item).clone(), Vec::new()));
            }
            Kind::String => env = env.bind(name.clone(), Value::string("")),
            _ => {
                let mut m = format!("Cannot set {} {name} to empty array or string", decl.ty);
                if decl.ty.optional {
                    m.push_str(&format!("; perhaps you want --none {name}"));
                }
                return Err(input_error(m, false));
            }
        }
    }
    for name in args.none {
        let Some(decl) = lookup(name) else {
            return Err(input_error(
                format!("No such input to {}: {name}", exe.name()),
                true,
            ));
        };
        if !decl.ty.optional {
            return Err(input_error(
                format!("Cannot set non-optional input {} {name} to None", decl.ty),
                false,
            ));
        }
        env = env.bind(name.clone(), Value::null());
    }

    // merge adjacent "x=" "y" into "x=y"
    let mut items: Vec<String> = args.inputs.to_vec();
    let mut i = 0;
    while i < items.len() {
        let n = items[i].chars().count();
        if n > 1 && items[i].find('=') == Some(items[i].len() - 1) && i + 1 < items.len() {
            let next = items.remove(i + 1);
            items[i].push_str(&next);
        }
        i += 1;
    }
    for item in &items {
        let parts = item.split_once('=');
        let valid = item.chars().next().is_some_and(char::is_alphabetic)
            && parts.is_some_and(|(k, _)| !k.is_empty());
        let Some((name, s_value)) = parts.filter(|_| valid) else {
            return Err(input_error(
                format!("Invalid input name=value pair: {item}"),
                true,
            ));
        };
        let mut decl = lookup(name).cloned();
        if decl.is_none() {
            // runtime overrides
            let nmparts: Vec<&str> = name.split('.').collect();
            for word in ["requirements", "runtime"] {
                if let Some(idx) = nmparts.iter().position(|p| *p == word)
                    && nmparts.len() > idx + 1
                {
                    let mut base: Vec<String> =
                        nmparts[..idx].iter().map(|s| s.to_string()).collect();
                    base.push(format!("_{word}"));
                    if let Some(d) = lookup(&base.join(".")) {
                        decl = Some(d.clone());
                        break;
                    }
                }
            }
        }
        let Some(decl) = decl else {
            return Err(input_error(
                format!("No such input to {}: {name}", exe.name()),
                true,
            ));
        };
        let v = runner_input_value(s_value, &decl.ty, root)?;
        let existing = env.resolve(name).cloned();
        match existing {
            Some(existing) if !json_keys.iter().any(|k| k == name) => {
                let (Data::Array(old), Data::Array(new)) = (&existing.data, &v.data) else {
                    return Err(input_error(
                        format!("non-array input {name} duplicated"),
                        true,
                    ));
                };
                let mut items = old.items.clone();
                items.extend(new.items.iter().cloned());
                let merged = Value::array(old.item_type.clone(), items);
                env = env.map(|n, x| {
                    Some((
                        n.to_string(),
                        if n == name { merged.clone() } else { x.clone() },
                    ))
                });
            }
            _ => {
                env = env.bind(name.to_string(), v);
                json_keys.retain(|k| k != name);
            }
        }
    }

    let missing: Vec<&str> = exe
        .interface()
        .required_inputs
        .iter()
        .map(|(n, _)| n.as_str())
        .filter(|n| !env.has_binding(n))
        .collect();
    if args.check_required && !missing.is_empty() {
        return Err(input_error(
            format!(
                "missing required inputs for {}: {}",
                exe.name(),
                missing.join(", ")
            ),
            true,
        ));
    }
    let namespace = match exe {
        Exe::Workflow(w) => w.name.as_str(),
        Exe::Task(_) => "",
    };
    let json = values_to_json(&env, namespace)?;
    Ok((exe, env, json))
}

/// Inputs from the `--input` file (miniwdl's `runner_input_json_file`): JSON or
/// YAML, loaded as YAML.
fn input_json_file(
    available: &[(String, InputDecl)],
    namespace: &str,
    input_file: Option<&str>,
    root: Option<&str>,
) -> Result<Env, Stop> {
    let Some(input_file) = input_file.map(py::strip).filter(|f| !f.is_empty()) else {
        return Ok(Bindings::new());
    };
    let python = |class: &'static str, m: String| Stop::from(RunError::new(Class::Other(class), m));
    let text = if input_file.starts_with('{') {
        input_file.to_string()
    } else {
        let bytes = if input_file == "-" {
            let mut bytes = Vec::new();
            std::io::stdin()
                .read_to_end(&mut bytes)
                .map_err(|e| python("OSError", e.to_string()))?;
            bytes
        } else if ugc_wdl_lang::http::is_url(input_file) {
            ugc_wdl_lang::http::download(input_file).map_err(|e| python(e.class, e.message))?
        } else {
            let path =
                ugc_wdl_lang::resolve_file_import(input_file, &[], None).map_err(|e| match e {
                    LoadError::NotFound(uri) => {
                        python("FileNotFoundError", ugc_wdl_lang::not_found_message(&uri))
                    }
                    _ => python("OSError", String::new()),
                })?;
            std::fs::read(&path)
                .map_err(|e| python(py::os_error_class(&e), py::os_error(&e, &path)))?
        };
        py::decode_text(&bytes).map_err(|m| python("UnicodeDecodeError", m))?
    };
    let yaml = ugc_wdl_lang::yaml::load(&text).map_err(|e| python(e.class, e.message))?;
    let (ugc_wdl_lang::yaml::Data::Dict(items) | ugc_wdl_lang::yaml::Data::OrderedDict(items)) =
        yaml.get(yaml.root())
    else {
        return Err(input_error(
            "check JSON input; expected top-level object",
            false,
        ));
    };
    let env = values_from_yaml(&yaml, items, available, namespace).map_err(|mut e| {
        if matches!(e.class, Class::Input) {
            e.message = format!("check JSON input; {}", e.message);
        }
        Stop::from(e)
    })?;
    let env = rewrite_env_paths(&env, &mut |p, isdir| {
        validate_input_path(p, isdir, root).map(Some)
    })?;
    Ok(env)
}

/// A value for an input from the command line (miniwdl's `runner_input_value`).
fn runner_input_value(s: &str, ty: &Type, root: Option<&str>) -> Result<Value, Stop> {
    let python = |class: &'static str, m: String| Stop::from(RunError::new(Class::Other(class), m));
    match &ty.kind {
        Kind::String => Ok(Value::string(s)),
        Kind::File | Kind::Directory => {
            let directory = matches!(ty.kind, Kind::Directory);
            let path = validate_input_path(&expanduser(s), directory, root)?;
            if directory {
                Ok(Value::directory(&path))
            } else {
                Value::file(&path).map_err(|e| input_error(e.message, false))
            }
        }
        Kind::Boolean => match s {
            "true" => Ok(Value::boolean(true)),
            "false" => Ok(Value::boolean(false)),
            _ => Err(input_error(
                format!("Boolean input should be true or false instead of `{s}'"),
                false,
            )),
        },
        Kind::Int => py::parse_int(s)
            .map(Value::int)
            .map_err(|m| python("ValueError", m)),
        Kind::Float => py::parse_float(s)
            .map(Value::float)
            .map_err(|m| python("ValueError", m)),
        Kind::Array { item, .. }
            if matches!(
                item.kind,
                Kind::String | Kind::File | Kind::Directory | Kind::Int | Kind::Float
            ) =>
        {
            let v = runner_input_value(s, item, root)?;
            Ok(Value::array((**item).clone(), vec![v]))
        }
        Kind::Pair { .. } | Kind::Map { .. } | Kind::Struct { .. } => {
            let j = Json::loads(s).map_err(|e| {
                input_error(
                    format!(
                        "Invalid JSON for input of type {ty}, check syntax and shell quoting: {e}"
                    ),
                    false,
                )
            })?;
            Value::from_json(ty, &j).map_err(|e| {
                let pos = ugc_wdl_core::runtime::error::SourcePos {
                    uri: String::new(),
                    abspath: String::new(),
                    line: 0,
                    column: 0,
                };
                Stop::from(RunError::from_eval(e, &pos))
            })
        }
        Kind::Any => {
            if let Ok(i) = py::parse_int(s) {
                return Ok(Value::int(i));
            }
            if let Ok(x) = py::parse_float(s) {
                return Ok(Value::float(x));
            }
            Ok(Value::string(s))
        }
        _ => Err(input_error(
            format!(
                "No command-line support yet for inputs of type {ty}; workaround: specify in JSON file with --input"
            ),
            false,
        )),
    }
}

/// `os.path.expanduser`
fn expanduser(path: &str) -> String {
    if (path == "~" || path.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{}{}", home.trim_end_matches('/'), &path[1..]);
    }
    path.to_string()
}

/// Check an input file or directory: it exists, is within `root`, and (for a
/// directory) has no symlinks leading out (miniwdl's `validate_input_path`).
fn validate_input_path(
    path: &str,
    directory: bool,
    root: Option<&str>,
) -> Result<String, RunError> {
    let Some(root) = root.filter(|_| !downloadable(path, directory)) else {
        return Ok(path.to_string());
    };
    let found = if directory {
        is_dir(path)
    } else {
        is_file(path)
    };
    if !found {
        return Err(RunError::input(format!(
            "{} not found: {path}",
            if directory { "Directory" } else { "File" }
        )));
    }
    let path = py::abspath(path);
    if !py::path_really_within(&path, root) {
        return Err(RunError::input(format!(
            "File & Directory inputs must be located within the configured `file_io.root' directory `{root}' unlike `{path}'"
        )));
    }
    if directory {
        let entries = walk(&path).map_err(|(e, dir)| RunError::os(&e, &dir))?;
        for entry in entries {
            for f in entry.file_paths() {
                if f.is_symlink() {
                    let target = std::fs::read_link(&f).ok();
                    let bad = !f.exists()
                        || target.is_none_or(|t| t.is_absolute())
                        || !really_within(&f, &path);
                    if bad {
                        return Err(RunError::input(format!(
                            "Input Directory contains unusable symlink: {path}"
                        )));
                    }
                }
            }
        }
    }
    Ok(path)
}

/// Describe the inputs and outputs on standard error (miniwdl's
/// `runner_input_help`).
pub(crate) fn runner_input_help(sources: &Sources, exe: Exe) {
    let tty = std::io::stderr().is_terminal();
    let bold = |line: &str| {
        if tty {
            format!("\x1b[1m{line}\x1b[0m")
        } else {
            line.to_string()
        }
    };
    let uri = match exe {
        Exe::Task(t) => sources.task(t).uri,
        Exe::Workflow(w) => sources.workflow(w).uri,
    };
    let name = exe.name();
    let mut out = vec![
        String::new(),
        bold(&format!("{name} ({uri})")),
        bold(&"-".repeat(name.chars().count() + uri.chars().count() + 3)),
    ];
    let (meta, input_section) = match exe {
        Exe::Task(t) => (&t.parameter_meta, t.inputs.is_some()),
        Exe::Workflow(w) => (&w.parameter_meta, w.inputs.is_some()),
    };
    let help = |name: &str, out: &mut Vec<String>| {
        let text = meta
            .iter()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| match v {
                ugc_wdl_lang::ast::MetaValue::String(s) => Some(s.clone()),
                ugc_wdl_lang::ast::MetaValue::Object(m) => m.iter().find_map(|(k, v)| match v {
                    ugc_wdl_lang::ast::MetaValue::String(s) if k == "help" => Some(s.clone()),
                    _ => None,
                }),
                _ => None,
            });
        if let Some(text) = text {
            out.extend(py::wrap(&text, 96).into_iter().map(|l| format!("    {l}")));
        }
    };
    let iface = exe.interface();
    out.push(bold("\nrequired inputs:"));
    for (n, d) in &iface.required_inputs {
        out.push(bold(&format!("  {} {n}", d.ty)));
        help(n, &mut out);
    }
    let optional: Vec<&(String, InputDecl)> = iface
        .available_inputs
        .iter()
        .filter(|(n, _)| !iface.required_inputs.iter().any(|(r, _)| r == n))
        .filter(|(n, _)| !n.rsplit('.').next().unwrap_or(n).starts_with('_'))
        // without an input{} section, declarations bound to a constant
        .filter(|(_, d)| input_section || d.default.as_ref().is_none_or(is_constant_expr))
        .collect();
    if !optional.is_empty() {
        out.push(bold("\noptional inputs:"));
        for (n, d) in optional {
            let line = bold(&format!("  {} {n}", d.ty));
            match &d.default {
                Some(e) => out.push(format!("{line} = {e}")),
                None => out.push(line),
            }
            help(n, &mut out);
        }
    }
    out.push(bold("\noutputs:"));
    for (n, ty) in &iface.outputs {
        out.push(bold(&format!("  {ty} {n}")));
    }
    for line in out {
        eprintln!("{line}");
    }
}

/// Whether an expression is "constant", for the help of a task or workflow
/// without an input{} section (miniwdl's `is_constant_expr`).
fn is_constant_expr(e: &ugc_wdl_lang::ast::Expr) -> bool {
    use ugc_wdl_lang::ast::{ExprKind, StringPart};
    match &e.kind {
        ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Boolean(_) => true,
        ExprKind::String(lit) => matches!(lit.parts[..], [] | [StringPart::Text(_)]),
        ExprKind::Array(items) => items.iter().all(is_constant_expr),
        _ => false,
    }
}

/// Copy the WDL source and its local imports into `dir` (miniwdl's
/// `copy_source`).
fn copy_source(doc: &Document, dir: &str) -> std::io::Result<()> {
    let mut docs: Vec<&Document> = Vec::new();
    let mut queue: Vec<&Document> = vec![doc];
    while let Some(d) = queue.pop() {
        docs.push(d);
        for imp in &d.imports {
            if !imp.uri.starts_with("http:")
                && !imp.uri.starts_with("https:")
                && !imp.uri.starts_with('/')
            {
                queue.push(&imp.doc);
            }
        }
    }
    let paths: Vec<&str> = docs.iter().map(|d| d.abspath.as_str()).collect();
    let mut common = paths[0].to_string();
    for p in &paths[1..] {
        let n = common
            .chars()
            .zip(p.chars())
            .take_while(|(a, b)| a == b)
            .count();
        common = common.chars().take(n).collect();
    }
    let lcp = py::dirname(&common).to_string();
    for d in docs {
        let rp = d.abspath[lcp.len()..].trim_start_matches('/');
        let path = py::join(dir, rp);
        std::fs::create_dir_all(py::dirname(&path))?;
        write_atomic(&d.source, &path, "")?;
    }
    Ok(())
}
