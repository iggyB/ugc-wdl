mod archive;
mod background;
mod check;
mod cleanup;
mod cli;
mod configure;
mod eval;
mod input_template;
mod localize;
mod plan;
mod report;
mod run;
mod self_test;
#[cfg(feature = "tui")]
mod tui;
mod zip;

use std::process::ExitCode;

use clap::Parser;
use cli::{Cli, Command};

/// The stack ugc-wdl runs with: as Python's recursion (which miniwdl lets go
/// as deep as it can), ugc-wdl's goes as deep as documents and inputs nest.
const STACK_SIZE: usize = 256 << 20;

fn main() -> ExitCode {
    let thread = std::thread::Builder::new()
        .name("main".into())
        .stack_size(STACK_SIZE)
        .spawn(cli_main);
    match thread {
        Ok(thread) => thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        // (without that much memory to spare, on this thread's stack)
        Err(_) => cli_main(),
    }
}

fn cli_main() -> ExitCode {
    // Paths are handled as text throughout, so an argument that isn't UTF-8
    // (which the parser would let through as a path) can't be used as given.
    if let Some(arg) = std::env::args_os().find(|a| a.to_str().is_none()) {
        eprintln!(
            "ugc-wdl: arguments have to be UTF-8, which this one isn't: {}",
            arg.to_string_lossy()
        );
        return ExitCode::from(2);
    }
    if let Some(line) = cli::version_as_miniwdl(std::env::args()) {
        println!("{line}");
        return ExitCode::SUCCESS;
    }
    match Cli::parse().command {
        Command::Check(args) => check::check(&args),
        Command::Eval(args) => eval::eval(&args),
        Command::Configure(args) => configure::configure(&args),
        Command::Run(args) => run::run(&args),
        Command::RunSelfTest(args) => self_test::run_self_test(&args),
        Command::InputTemplate(args) => input_template::input_template(&args),
        Command::Zip(args) => zip::zip(&args),
        Command::Localize(args) => localize::localize(&args),
        Command::Tui(args) => tui_command(&args),
        Command::Cleanup(args) => cleanup::cleanup(&args),
        Command::Report(args) => report::report(&args),
        Command::DebugParse(args) => {
            debug_parse(&args);
            ExitCode::SUCCESS
        }
    }
}

#[cfg(feature = "tui")]
fn tui_command(args: &cli::TuiArgs) -> ExitCode {
    tui::tui(args)
}

#[cfg(not(feature = "tui"))]
fn tui_command(_: &cli::TuiArgs) -> ExitCode {
    eprintln!("ugc-wdl: this build has no TUI (built without the `tui` feature)");
    ExitCode::from(2)
}

/// Print `OK<TAB>path` or `ERR<TAB>path<TAB>error` for each file.
fn debug_parse(args: &cli::DebugParseArgs) {
    for path in &args.files {
        let result = std::fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| ugc_wdl_lang::source_text(&bytes).map_err(|e| e.to_string()))
            .and_then(|text| ugc_wdl_lang::parse_document(&text, None).map_err(|e| e.to_string()));
        match result {
            Ok(_) => println!("OK\t{}", path.display()),
            Err(e) => println!("ERR\t{}\t{}", path.display(), e.replace(['\t', '\n'], " ")),
        }
    }
}
