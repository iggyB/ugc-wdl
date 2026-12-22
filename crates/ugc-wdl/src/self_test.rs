//! `ugc-wdl run-self-test`: check and run a short workflow that downloads a
//! file and a directory and runs a task in a container, as `miniwdl
//! run_self_test` does, to test the system's configuration.

use std::process::ExitCode;

use clap::Parser;
use ugc_wdl_core::runtime::fs::{gettempdir, make_temp_dir};
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use crate::cli::{Cli, Command, RunSelfTestArgs};

/// miniwdl's test workflow
const TEST_WDL: &str = include_str!("self_test.wdl");
const NAMES: [&str; 2] = ["Alyssa P. Hacker", "Ben Bitdiddle"];
const REMOTE_NAMES: &str =
    "https://raw.githubusercontent.com/chanzuckerberg/miniwdl/main/tests/alyssa_ben.txt";
const REFERENCE_DATA: &str = "s3://1000genomes/phase3/integrated_sv_map/supporting/breakpoints/";

pub fn run_self_test(args: &RunSelfTestArgs) -> ExitCode {
    let dn = match &args.dir {
        Some(dn) => match std::fs::create_dir_all(dn) {
            Ok(()) => dn.clone(),
            Err(e) => return crash("OSError", &py::os_error(&e, dn)),
        },
        None => match make_temp_dir(&gettempdir(), "miniwdl_run_self_test_") {
            Ok(dn) => dn,
            Err(e) => return crash("OSError", &e.to_string()),
        },
    };
    let names = py::join(&dn, "names.txt");
    let wdl = py::join(&dn, "test.wdl");
    let written = std::fs::write(&names, format!("{}\n", NAMES.join("\n")))
        .map_err(|e| py::os_error(&e, &names))
        .and_then(|()| std::fs::write(&wdl, TEST_WDL).map_err(|e| py::os_error(&e, &wdl)));
    if let Err(m) = written {
        return crash("OSError", &m);
    }

    let check = Cli::parse_from(["ugc-wdl", "check", wdl.as_str()]);
    if let Command::Check(check) = check.command {
        let status = crate::check::check(&check);
        if status != ExitCode::SUCCESS {
            return status;
        }
    }

    let log = py::join(&dn, "miniwdl_run_self_test.log");
    let run_dir = if dn == "." || dn == "./" {
        py::getcwd()
    } else {
        dn.clone()
    };
    let mut argv: Vec<String> = [
        "ugc-wdl",
        "run",
        &wdl,
        &format!("remote_names={REMOTE_NAMES}"),
        &format!("reference_data={REFERENCE_DATA}"),
        "--dir",
        &run_dir,
        "--no-cache",
        "--debug",
        "-e",
        &log,
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    if args.as_me {
        argv.push("--as-me".into());
    }
    if let Some(cfg) = &args.cfg {
        argv.extend(["--cfg".into(), cfg.clone()]);
    }
    if args.log_json {
        argv.push("--log-json".into());
    }
    let Command::Run(run) = Cli::parse_from(argv).command else {
        unreachable!("the arguments are for run");
    };
    let status = crate::run::run(&run);
    if status != ExitCode::SUCCESS {
        return fail(status, &log);
    }
    if let Err(m) = check_outputs(&py::join(&run_dir, "_LAST")) {
        eprintln!("AssertionError: {m}");
        return fail(ExitCode::from(1), &log);
    }

    eprintln!(
        "\nugc-wdl run_self_test OK (v{}); try `ugc-wdl configure` to set common options \
         or show current selections.",
        env!("CARGO_PKG_VERSION")
    );
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("* Note: running ugc-wdl as root is usually avoidable (see docs)");
    }
    ExitCode::SUCCESS
}

/// Check the outputs of the run in `dir`.
fn check_outputs(dir: &str) -> Result<(), String> {
    let path = py::join(dir, "outputs.json");
    let text = std::fs::read_to_string(&path).map_err(|e| py::os_error(&e, &path))?;
    let outputs = Json::loads(&text).map_err(|e| e.to_string())?;
    let output = |name: &str| match &outputs {
        Json::Object(items) => items
            .iter()
            .find(|(k, _)| k == &format!("hello_caller.{name}"))
            .map(|(_, v)| v.clone())
            .ok_or_else(|| format!("no output {name}")),
        _ => Err("outputs.json isn't an object".to_string()),
    };
    let strings = |j: Json| match j {
        Json::Array(items) => items
            .into_iter()
            .map(|i| match i {
                Json::Str(s) => Ok(s),
                other => Err(format!("unexpected {}", other.dumps(None))),
            })
            .collect::<Result<Vec<String>, String>>(),
        other => Err(format!("unexpected {}", other.dumps(None))),
    };
    let expect = |name: &str, actual: Json, expected: Json| {
        if actual == expected {
            Ok(())
        } else {
            Err(format!(
                "{name} is {} instead of {}",
                actual.dumps(None),
                expected.dumps(None)
            ))
        }
    };
    let messages: Vec<String> = NAMES.iter().map(|n| format!("Hello, {n}!")).collect();
    expect(
        "messages",
        output("messages")?,
        Json::Array(messages.iter().cloned().map(Json::Str).collect()),
    )?;
    expect(
        "reference_file_counts",
        output("reference_file_counts")?,
        Json::Array(vec![Json::Int(2), Json::Int(2)]),
    )?;
    expect(
        "remote_names_lines",
        output("remote_names_lines")?,
        Json::Int(3),
    )?;
    let directories = strings(output("message_directories")?)?;
    if directories.len() != NAMES.len() {
        return Err(format!("{} message_directories", directories.len()));
    }
    for (directory, message) in directories.iter().zip(&messages) {
        let path = py::join(directory, "message.txt");
        let text = std::fs::read_to_string(&path).map_err(|e| py::os_error(&e, &path))?;
        if text.trim_end() != message {
            return Err(format!("{path} says {:?}", text.trim_end()));
        }
    }
    Ok(())
}

/// Stop after the test failed, with hints.
fn fail(status: ExitCode, log: &str) -> ExitCode {
    eprintln!(
        "* Hint: ensure Docker is installed & running{}\n\
         * To request help at https://github.com/iggyB/ugc-wdl/issues\n  \
         attach the log file {log}",
        if cfg!(target_os = "macos") {
            "; and on macOS override the environment variable TMPDIR=/tmp/"
        } else {
            ", and user has permission to control it per\n  \
             https://docs.docker.com/install/linux/linux-postinstall/#manage-docker-as-a-non-root-user"
        }
    );
    status
}

/// Stop for an error miniwdl doesn't catch.
fn crash(class: &str, message: &str) -> ExitCode {
    eprintln!("{class}: {message}");
    ExitCode::from(1)
}
