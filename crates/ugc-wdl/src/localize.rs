//! `ugc-wdl localize`: download the URI inputs in an input file (and those
//! given with --file and --directory) into the download cache ahead of a run,
//! as `miniwdl localize` does.

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::rc::Rc;

use ugc_wdl_core::config::{Config, Env as ConfigEnv};
use ugc_wdl_core::msg;
use ugc_wdl_core::runtime::cache::CallCache;
use ugc_wdl_core::runtime::driver::{Driver, Target};
use ugc_wdl_core::runtime::error::RunError;
use ugc_wdl_core::runtime::log::{Hub, Level};
use ugc_wdl_core::runtime::outputs::warn_struct_extra;
use ugc_wdl_core::runtime::settings::Settings;
use ugc_wdl_core::runtime::stdlib::downloadable;
use ugc_wdl_core::runtime::values::rewrite_env_paths;
use ugc_wdl_core::runtime::workflow::Sources;
use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::value::Value;
use ugc_wdl_lang::{LoadOptions, py};

use crate::check::Report;
use crate::cli::LocalizeArgs;
use crate::run::{InputArgs, backend, input_failure, runner_input, truthy};

/// The workflow that downloads the URIs, as its inputs (miniwdl's, indented as
/// it is, which shows in the positions its log gives).
const LOCALIZER_WDL: &str = "
            version development
            workflow localize {
                input {
                    Array[File] files
                    Array[Directory] directories
                }
                output {
                    Array[File] downloaded_files = files
                    Array[Directory] downloaded_directories = directories
                }
            }
            ";

pub fn localize(args: &LocalizeArgs) -> ExitCode {
    let until_the_run = crate::zip::exit_cleanly_on_signals();
    let level = if args.language.debug {
        Level::Debug
    } else if args.verbose {
        Level::Verbose
    } else {
        Level::Notice
    };
    let log_json =
        args.log_json || std::env::var("MINIWDL__LOGGING__JSON").is_ok_and(|v| truthy(&v));
    let no_color = args.no_color || std::env::var_os("NO_COLOR").is_some();
    let hub = Hub::new(level, log_json, no_color);
    let logger = hub.logger("miniwdl-localize");

    // configuration
    if args.cfg.as_ref().is_some_and(|cfg| !cfg.is_file()) {
        eprintln!("AssertionError: --cfg file not found");
        return ExitCode::from(1);
    }
    let mut config = match Config::load(args.cfg.as_deref(), ConfigEnv::from_process()) {
        Ok(c) => c,
        Err(e) => {
            logger.error(e.to_string());
            return ExitCode::from(2);
        }
    };
    let original_get = match config.get_bool("download_cache", "get") {
        Ok(get) => get,
        Err(e) => {
            logger.error(e.to_string());
            return ExitCode::from(2);
        }
    };
    if original_get && args.no_cache {
        config.set_override("download_cache", "get", "false");
    }
    let settings = match Settings::load(&config) {
        Ok(s) => s,
        Err(e) => {
            logger.error(e.to_string());
            return ExitCode::from(2);
        }
    };
    let cache_dir = config.get("download_cache", "dir").unwrap_or_default();
    logger.notice(msg!(
        "effective configuration",
        put = settings.download_cache_put,
        get = settings.download_cache_get,
        dir = cache_dir.clone(),
        ignore_query = settings.download_cache_ignore_query,
        enable_patterns = settings.download_cache_enable_patterns.clone(),
        disable_patterns = settings.download_cache_disable_patterns.clone(),
    ));

    // the URIs (in sets, which miniwdl logs in no particular order)
    let mut files: BTreeSet<String> = args.file.iter().chain(&args.uri).cloned().collect();
    let mut directories: BTreeSet<String> = args.directory.iter().cloned().collect();
    if let (Some(wdlfile), Some(infile)) = (&args.wdlfile, &args.infile) {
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
        let doc = match ugc_wdl_lang::load(wdlfile, &options) {
            Ok(doc) => doc,
            Err(e) => {
                let mut report = Report::default();
                let status = report.top_level(&e, options.check_quant, false);
                eprint!("{}", report.text);
                return ExitCode::from(status);
            }
        };
        let input_args = InputArgs {
            task: args.task.as_deref(),
            input: Some(infile),
            check_required: false,
            ..InputArgs::default()
        };
        let inputs = match runner_input(&doc, &input_args, Some("/")) {
            Ok((_, inputs, _)) => inputs,
            Err(stop) => return input_failure(&stop.error),
        };
        for (name, v) in inputs.iter() {
            warn_struct_extra(&logger, name, v);
        }
        let scanned = rewrite_env_paths(&inputs, &mut |uri, directory| {
            if downloadable(uri, directory) {
                if directory {
                    directories.insert(uri.to_string());
                } else {
                    files.insert(uri.to_string());
                }
            }
            Ok(Some(uri.to_string()))
        });
        if let Err(e) = scanned {
            return crash(&e);
        }
    }
    if files.is_empty() && directories.is_empty() {
        logger.warning(
            "nothing to do; if inputs use special URI schemes, make sure necessary downloader \
             plugin(s) are installed and enabled",
        );
        return ExitCode::SUCCESS;
    }

    if !settings.download_cache_put {
        logger.error(
            "configuration section \"download_cache\", option \"put\" (env \
             MINIWDL__DOWNLOAD_CACHE__PUT) must be true for this operation to be effective",
        );
        return ExitCode::from(2);
    }
    let root = config.get("file_io", "root").unwrap_or_default();
    if cache_dir.starts_with('/') && !py::path_really_within(&cache_dir, &root) {
        logger.error(msg!(
            "configuration error: `download_cache.dir' must be within the `file_io.root' directory",
            dir = cache_dir,
            root = root
        ));
        return ExitCode::from(2);
    }

    // leave out the URIs that the download cache won't keep
    let disabled = {
        let cache = match CallCache::new(&settings, &logger) {
            Ok(cache) => cache,
            Err(e) => return crash(&e),
        };
        let disabled_files: Vec<String> = files
            .iter()
            .filter(|u| cache.download_path(u, false).is_none())
            .cloned()
            .collect();
        let disabled_dirs: Vec<String> = directories
            .iter()
            .filter(|u| cache.download_path(u, true).is_none())
            .cloned()
            .collect();
        for u in &disabled_files {
            files.remove(u);
        }
        for u in &disabled_dirs {
            directories.remove(u);
        }
        disabled_files
            .into_iter()
            .chain(disabled_dirs)
            .collect::<BTreeSet<String>>()
    };
    if !disabled.is_empty() {
        logger.notice(msg!(
            "URIs found but not cacheable per configuration",
            uri = disabled.into_iter().collect::<Vec<_>>()
        ));
    }
    if files.is_empty() && directories.is_empty() {
        logger.warning("nothing to do; check configured enable_patterns and disable_patterns");
        return ExitCode::SUCCESS;
    }
    let files: Vec<String> = files.into_iter().collect();
    let directories: Vec<String> = directories.into_iter().collect();
    logger.notice(msg!(
        "starting downloads",
        files = files.clone(),
        directories = directories.clone()
    ));

    // Run a workflow taking the URIs as its inputs, which downloads them into
    // the cache. (miniwdl runs it with the configuration loaded afresh, without
    // --cfg and --no-cache, so that they don't take effect; ugc-wdl keeps
    // them.)
    let doc = ugc_wdl_lang::load_text("", LOCALIZER_WDL).expect("the localizer workflow is valid");
    let workflow = doc.workflow.as_ref().expect("the localizer has a workflow");
    let mut inputs: Env = Bindings::new();
    for (name, uris) in [("files", &files), ("directories", &directories)] {
        let (_, decl) = workflow
            .interface
            .available_inputs
            .iter()
            .find(|(n, _)| n == name)
            .expect("the localizer's inputs");
        let json = Json::Array(uris.iter().map(|u| Json::Str(u.clone())).collect());
        match Value::from_json(&decl.ty, &json) {
            Ok(v) => inputs = inputs.bind(name, v),
            Err(e) => {
                eprintln!("InputError: {} (in {name})", e.message);
                return ExitCode::from(1);
            }
        }
    }
    let backend = match backend(&settings, &logger) {
        Ok(b) => b,
        Err(status) => return status,
    };
    let cache = match CallCache::new(&settings, &logger) {
        Ok(cache) => cache,
        Err(e) => return crash(&e),
    };
    let run_dir = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
    let sources = Sources::new(&doc);
    let driver = Driver::new(
        Rc::new(settings),
        hub.logger("wdl"),
        &sources,
        backend,
        cache,
    );
    drop(until_the_run);
    let outcome = driver.run(Target::Workflow(workflow), &inputs, Some(&run_dir));
    if let Err(e) = &outcome.result {
        return crash(e);
    }

    if !original_get {
        logger.warning(
            "future runs won't use the cache unless configuration section \"download_cache\", \
             key \"get\" (env MINIWDL__DOWNLOAD_CACHE__GET) is set to true",
        );
    }
    ExitCode::SUCCESS
}

/// Stop for an error miniwdl doesn't catch, printing the exceptions as at the
/// end of Python's traceback.
fn crash(e: &RunError) -> ExitCode {
    let mut chain = vec![e];
    while let Some(cause) = &chain[chain.len() - 1].cause {
        chain.push(cause);
    }
    let text: Vec<String> = chain
        .iter()
        .rev()
        .map(|e| format!("{}: {}", e.class_name(), e.message))
        .collect();
    eprintln!(
        "{}",
        text.join("\n\nThe above exception was the direct cause of the following exception:\n\n")
    );
    ExitCode::from(1)
}
