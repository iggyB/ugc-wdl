//! `ugc-wdl configure`: show the effective configuration, or ask a few
//! questions and write a configuration file, as `miniwdl configure` does.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use ugc_wdl_core::config::{self, Config, Env};
use ugc_wdl_core::msg;
use ugc_wdl_core::runtime::log::{Hub, Level, Logger};
use ugc_wdl_lang::py;

use crate::cli::ConfigureArgs;
use crate::run::die;

const CALL_CACHE: &str = "
CALL CACHE: upon task/workflow success, store a copy of JSON output in a central directory where it
can be reused for subsequent runs of the same WDL & input. The JSON files reference input & output
files at their original locations, and invalidate automatically if any such file is deleted or
changed (mtime).
";
const DOWNLOAD_CACHE: &str = "
DOWNLOAD CACHE: upon downloading a File or Directory input URI (https:// s3:// etc.), store it in a
central directory where it can be reused for subsequent run inputs with the same URI (even if the
WDL differs). If a subsequent run finds a cached copy, it does NOT check whether the remote URI
content may have changed.
";
const AWS_CREDENTIALS: &str = "
HOST AWS CREDENTIALS: allow S3 transfers to adopt AWS credentials from host AWS CLI configuration
(the AWS_* environment variables or ~/.aws/credentials). This is usually needed for access to
non-public S3 objects only when NOT running on an EC2 instance (where S3 tools can contact the
instance metadata service to assume an instance profile automatically).
";
const DOCUMENTATION: &str =
    "https://miniwdl.readthedocs.io/en/latest/runner_reference.html#configuration";

type Options = BTreeMap<String, BTreeMap<String, String>>;

/// The built-in defaults, in ugc-wdl's repository.
fn defaults_url() -> String {
    format!(
        "https://github.com/iggyB/ugc-wdl/blob/v{}/crates/ugc-wdl-core/src/default.cfg",
        env!("CARGO_PKG_VERSION")
    )
}

pub fn configure(args: &ConfigureArgs) -> ExitCode {
    let hub = Hub::new(
        Level::Verbose,
        false,
        std::env::var_os("NO_COLOR").is_some(),
    );
    let logger = hub.logger("miniwdl-configure");
    let cfg = args.file.as_ref().map(|p| p.to_string_lossy().into_owned());
    if args.show || !args.force {
        match configure_existing(&logger, cfg.as_deref(), args.show) {
            Ok(true) => return ExitCode::SUCCESS,
            Ok(false) => (),
            Err(e) => {
                logger.error(e);
                return ExitCode::from(2);
            }
        }
    }
    // (Unlike miniwdl, ugc-wdl shows the configuration without a terminal.)
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        die("`ugc-wdl configure` is for interactive use");
    }
    let cfg = cfg.unwrap_or_else(|| py::join(&config_home(), "miniwdl.cfg"));

    if Path::new(&cfg).exists() {
        // (with --force)
        logger.warning(format!(
            "Proceeding will overwrite existing configuration file at {cfg}"
        ));
        match yes("OVERWRITE?") {
            Some(true) => {
                if let Err(e) = std::fs::remove_file(&cfg) {
                    eprintln!("{}", py::os_error(&e, &cfg));
                    return ExitCode::from(1);
                }
            }
            Some(false) => return ExitCode::SUCCESS,
            None => return interrupted(),
        }
    }
    logger.notice(format!("Generating configuration file at {cfg}"));
    let Some(options) = ask() else {
        return interrupted();
    };
    if options.is_empty() {
        eprintln!();
        logger.warning("All selections match defaults; exiting");
        return ExitCode::SUCCESS;
    }

    let content = format_cfg(&options);
    println!("\n{content}\n");
    let _ = std::io::stdout().flush();
    let dn = py::dirname(&cfg);
    let header = format!(
        "# ugc-wdl configure v{} {}Z",
        env!("CARGO_PKG_VERSION"),
        utcnow()
    );
    let written = if dn.is_empty() {
        Ok(())
    } else {
        std::fs::create_dir_all(dn)
    }
    .and_then(|()| std::fs::write(&cfg, format!("{header}\n{content}\n")));
    if let Err(e) = written {
        eprintln!("{}", py::os_error(&e, &cfg));
        return ExitCode::from(1);
    }
    logger.notice(format!("Wrote configuration file {cfg}"));
    logger.notice("Edit the file manually to set advanced options available: ");
    logger.notice(format!("    {}", defaults_url()));
    logger.notice(
        "Runtime environment variables may override configuration file options; see documentation:",
    );
    logger.notice(format!("    {DOCUMENTATION}"));
    ExitCode::SUCCESS
}

/// Show the effective non-default options, if there's a configuration file (or
/// `always`), returning whether it did.
fn configure_existing(logger: &Logger, cfg: Option<&str>, always: bool) -> Result<bool, String> {
    let envlog: Vec<(String, String)> = ugc_wdl_core::config::process_env()
        .filter(|(k, _)| k.to_uppercase().starts_with("MINIWDL"))
        .collect();
    if !envlog.is_empty() {
        let fields = envlog
            .into_iter()
            .map(|(k, v)| (k, ugc_wdl_lang::json::Json::Str(v)))
            .collect();
        logger.info(ugc_wdl_core::runtime::log::Msg::structured(
            "environment",
            fields,
        ));
    }
    let config =
        Config::load(cfg.map(Path::new), Env::from_process()).map_err(|e| e.to_string())?;
    match &config.cfg_filename {
        Some(path) => logger.info(msg!(
            "read configuration file",
            path = path.display().to_string()
        )),
        None => logger.info("no configuration file found"),
    }
    if !(always || config.cfg_filename.is_some()) {
        return Ok(false);
    }
    logger.info(format!("see documentation: {DOCUMENTATION}"));
    logger.info(format!("see defaults: {}", defaults_url()));
    if !always {
        logger.info("set --force to overwrite existing configuration file");
    }
    let options = config.non_default_options().map_err(|e| e.to_string())?;
    if options.is_empty() {
        logger.notice("only default configuration options currently apply");
    } else {
        logger.notice("effective non-default options (including any environment variables):");
        println!("{}", format_cfg(&options));
    }
    Ok(true)
}

/// Ask about the options, returning those chosen, or `None` if the input ended.
fn ask() -> Option<Options> {
    let defaults = Config::from_defaults(Env::from_process()).ok();
    let default = |section: &str| {
        defaults
            .as_ref()
            .and_then(|c| c.get(section, "dir").ok())
            .unwrap_or_default()
    };
    let mut options = Options::new();
    let mut set = |section: &str, key: &str, value: &str| {
        options
            .entry(section.to_string())
            .or_default()
            .insert(key.to_string(), value.to_string());
    };

    println!("{CALL_CACHE}");
    if yes("ENABLE?")? {
        set("call_cache", "get", "true");
        set("call_cache", "put", "true");
        println!(
            "\nCall cache JSON file storage directory: {}",
            default("call_cache")
        );
        if yes("OVERRIDE?")? {
            set(
                "call_cache",
                "dir",
                text("? Call cache directory: ")?.trim(),
            );
        }
    }

    println!("{DOWNLOAD_CACHE}");
    if yes("ENABLE?")? {
        set("download_cache", "get", "true");
        set("download_cache", "put", "true");
        println!("\nDownload cache directory: {}", default("download_cache"));
        if yes("OVERRIDE?")? {
            set(
                "download_cache",
                "dir",
                text("? Download cache directory: ")?.trim(),
            );
        }
    }

    println!();
    if yes("Configure non-public Amazon s3:// access?")? {
        println!("{AWS_CREDENTIALS}");
        if yes("ENABLE?")? {
            set("download_awscli", "host_credentials", "true");
        }
    }
    Some(options)
}

/// Ask a yes/no question (yes by default), or `None` if the input ended.
fn yes(prompt: &str) -> Option<bool> {
    loop {
        let answer = text(&format!(" {prompt} (Y/n) "))?;
        match answer.trim().to_lowercase().as_str() {
            "" | "y" | "yes" => return Some(true),
            "n" | "no" => return Some(false),
            _ => (),
        }
    }
}

/// Read a line after a prompt, or `None` if the input ended.
fn text(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
    }
}

fn interrupted() -> ExitCode {
    println!();
    ExitCode::from(1)
}

/// The options as configuration file text, after a blank line (miniwdl's
/// `format_cfg`).
fn format_cfg(options: &Options) -> String {
    format!("\n{}", config::to_ini(options).trim_end_matches('\n'))
}

/// `$XDG_CONFIG_HOME`, or `~/.config`
fn config_home() -> String {
    match std::env::var("XDG_CONFIG_HOME") {
        Ok(d) if d.starts_with('/') => d,
        _ => py::join(&std::env::var("HOME").unwrap_or_default(), ".config"),
    }
}

/// The time in UTC as Python's `str(datetime.utcnow())` gives it.
fn utcnow() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // (as a time_t, which libc deprecates naming on musl)
    let secs = now.as_secs() as _;
    // SAFETY: an all-zero tm is valid, and gmtime_r only writes the struct we pass it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::gmtime_r(&secs, &mut tm) };
    let micros = now.subsec_micros();
    let mut s = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    if micros > 0 {
        s.push_str(&format!(".{micros:06}"));
    }
    s
}
