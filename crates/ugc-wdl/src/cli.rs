//! Command-line interface, mirroring `miniwdl`'s commands and flags.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

/// The version, and in a build from the repository the commit it was made
/// at: `0.2.0 (779af61)` (see build.rs).
pub const VERSION: &str = env!("UGC_WDL_VERSION");

/// The miniwdl release that ugc-wdl is compared with, and stands in for.
pub const MINIWDL_VERSION: &str = "1.15.0";

/// What `--version` says when the program is run under the name `miniwdl`
/// (through a link, to stand in for it): the miniwdl version first, in
/// miniwdl's own form, for whatever reads the version from there, and then
/// what it really is. `miniwdl v1.15.0 (ugc-wdl 0.3.0 779af61)`.
///
/// `args` are the program's, its name first. None when it isn't run as
/// `miniwdl`, or isn't asked for its version.
pub fn version_as_miniwdl(mut args: impl Iterator<Item = String>) -> Option<String> {
    let program = args.next()?;
    let name = std::path::Path::new(&program).file_name()?.to_str()?;
    let asked = args.next()?;
    if name != "miniwdl" || !matches!(asked.as_str(), "--version" | "-V") {
        return None;
    }
    let own = VERSION.replace(['(', ')'], "");
    Some(format!("miniwdl v{MINIWDL_VERSION} (ugc-wdl {own})"))
}

#[derive(Debug, Parser)]
#[command(
    name = "ugc-wdl",
    version = VERSION,
    about = "A small, fast WDL runner; a drop-in replacement for miniwdl"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Validate a WDL document; show an outline with lint warnings
    Check(CheckArgs),
    /// Generate runner config file / display effective config
    Configure(ConfigureArgs),
    /// Run workflow/task locally with built-in runtime
    Run(Box<RunArgs>),
    /// Run a short built-in workflow to test system configuration
    #[command(name = "run-self-test", alias = "run_self_test")]
    RunSelfTest(RunSelfTestArgs),
    /// Generate JSON template for WDL inputs
    #[command(name = "input-template", alias = "input_template")]
    InputTemplate(InputTemplateArgs),
    /// Evaluate a WDL expression
    #[command(long_about = "Evaluate an isolated WDL expression and print JSON value")]
    Eval(EvalArgs),
    /// Zip WDL source
    #[command(long_about = "Zip WDL source file along with all imports")]
    Zip(ZipArgs),
    /// Download URI input Files to local cache for use in subsequent runs
    #[command(
        long_about = "Prime the local download cache with URI File/Directory inputs found in \
                      Cromwell-style input JSON. This is only needed if it's useful to perform \
                      downloads in advance rather than on next run start."
    )]
    Localize(LocalizeArgs),
    /// Watch a run (running or finished) in a terminal UI, and cancel it or its calls
    Tui(TuiArgs),
    /// Delete old runs, keeping the newest successful ones and what they use
    #[command(
        long_about = "Delete old run directories under DIR, keeping the newest successful runs \
                      (--keep), the run _LAST points to, runs still going, and the calls of other \
                      runs that the kept runs use (outputs the call cache took from them). With \
                      --keep-cached, also keep what the call cache's entries point at."
    )]
    Cleanup(CleanupArgs),
    /// Write a run's timeline and resource usage report (report.html, trace.tsv)
    Report(ReportArgs),
    /// Parse WDL documents and print whether each one loads (for compatibility testing)
    #[command(name = "debug-parse", hide = true)]
    DebugParse(DebugParseArgs),
}

#[derive(Debug, Args)]
pub struct DebugParseArgs {
    /// WDL files to parse
    #[arg(value_name = "FILE", required = true)]
    pub files: Vec<PathBuf>,
}

/// Flags shared by commands that load WDL documents.
#[derive(Debug, Args)]
pub struct LanguageArgs {
    /// local directory to search for imports (can supply multiple times)
    #[arg(short = 'p', long = "path", value_name = "DIR")]
    pub path: Vec<PathBuf>,
    /// deny local imports from outside directory of main WDL file (or --path)
    #[arg(long)]
    pub no_outside_imports: bool,
    /// relax static typechecking of optional types, and permit coercion of T to Array[T]
    #[arg(long)]
    pub no_quant_check: bool,
    /// maximally verbose logging & exception tracebacks
    #[arg(long)]
    pub debug: bool,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// WDL document filename/URI
    #[arg(value_name = "WDL_URI", required = true)]
    pub uris: Vec<String>,
    /// exit with nonzero status code if any lint warnings are shown
    #[arg(long)]
    pub strict: bool,
    /// comma-separated set of warnings to disable globally
    #[arg(long, value_name = "Warning1,Warning2")]
    pub suppress: Option<String>,
    /// show warnings even if they have inline suppression comments
    #[arg(long)]
    pub no_suppress: bool,
    /// same as `--suppress CommandShellCheck` (kept for compatibility)
    #[arg(long, hide = true)]
    pub no_shellcheck: bool,
    /// print the digests of the tasks and workflows instead (the call cache's keys,
    /// for comparing them with miniwdl's)
    #[arg(long, hide = true)]
    pub digests: bool,
    /// also check these inputs for the document (a JSON or YAML file, or JSON),
    /// as `run` would: names, types, required inputs and that input files exist
    #[arg(short = 'i', long, value_name = "INPUT.json")]
    pub input: Option<String>,
    /// with --input: the task to check them for, in a document with several
    /// tasks and no workflow
    #[arg(long, value_name = "TASK_NAME", requires = "input")]
    pub task: Option<String>,
    #[command(flatten)]
    pub language: LanguageArgs,
}

#[derive(Debug, Args)]
#[command(override_usage = "ugc-wdl eval [OPTIONS] [DECL ...] EXPR")]
pub struct EvalArgs {
    /// Declarations in evaluator environment (e.g. 'Int n = 42'), then the WDL
    /// expression to evaluate (e.g. '[n, n/2]')
    #[arg(
        value_name = "DECL ... EXPR",
        required = true,
        allow_negative_numbers = true
    )]
    pub args: Vec<String>,
    /// WDL version (default: development)
    #[arg(
        short = 'v',
        long,
        value_name = "WDL_VERSION",
        default_value = "development"
    )]
    pub wdl_version: String,
    /// report type as well as JSON value
    #[arg(short = 't', long = "type")]
    pub report_type: bool,
    #[command(flatten)]
    pub language: LanguageArgs,
}

#[derive(Debug, Args)]
pub struct ConfigureArgs {
    /// existing or to-be-created config file location; default XDG_CONFIG_HOME/miniwdl.cfg
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    /// just show effective configuration
    #[arg(long)]
    pub show: bool,
    /// overwrite existing .cfg file
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct LocalizeArgs {
    /// WDL document filename/URI
    #[arg(value_name = "DOC.wdl")]
    pub wdlfile: Option<String>,
    /// input JSON filename (- for standard input) or literal object
    #[arg(value_name = "INPUT.json")]
    pub infile: Option<String>,
    /// name of task (for WDL documents with multiple tasks & no workflow)
    #[arg(long, value_name = "TASK_NAME")]
    pub task: Option<String>,
    /// additional File URI to process; if present then WDL & JSON may be omitted
    #[arg(long, value_name = "URI")]
    pub file: Vec<String>,
    /// additional Directory URI to process; if present then WDL & JSON may be omitted
    #[arg(long, value_name = "URI")]
    pub directory: Vec<String>,
    /// the same as --file (from before there was --directory)
    #[arg(long, value_name = "URI", hide = true)]
    pub uri: Vec<String>,
    /// if a URI is already cached, re-download and replace it
    #[arg(long)]
    pub no_cache: bool,
    /// configuration file to load (in preference to MINIWDL_CFG or XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)
    #[arg(long, value_name = "FILE")]
    pub cfg: Option<PathBuf>,
    /// increase logging detail & stream tasks' stderr
    #[arg(short = 'v', long, help_heading = "logging")]
    pub verbose: bool,
    /// disable colored logging and status bar on terminal (also set by NO_COLOR)
    #[arg(long, help_heading = "logging")]
    pub no_color: bool,
    /// write all logs in JSON
    #[arg(long, help_heading = "logging")]
    pub log_json: bool,
    #[command(flatten)]
    pub language: LanguageArgs,
}

#[derive(Debug, Args)]
pub struct ZipArgs {
    /// top-level WDL file
    #[arg(value_name = "WDL_FILE")]
    pub top_wdl: String,
    /// destination filename [WDL_FILE.zip]
    #[arg(short = 'o', long, value_name = "ZIP_FILE")]
    pub output: Option<String>,
    /// overwrite existing file
    #[arg(short = 'f', long)]
    pub force: bool,
    /// input JSON to include as defaults
    #[arg(
        short = 'i',
        long = "input",
        visible_alias = "inputs",
        value_name = "JSON_OR_FILE"
    )]
    pub input: Option<String>,
    /// Additional files, directories, or glob patterns to include in the zip. Files will be
    /// included relative to WDL source files. Can be supplied multiple times.
    #[arg(
        short = 'a',
        long = "additional",
        visible_alias = "add",
        value_name = "FILE"
    )]
    pub additional_files: Vec<String>,
    #[command(flatten)]
    pub language: LanguageArgs,
}

#[derive(Debug, Args)]
pub struct RunSelfTestArgs {
    /// run the test in specified directory, instead of some new temporary directory
    #[arg(long, value_name = "DIR")]
    pub dir: Option<String>,
    /// configuration file to load (in preference to MINIWDL_CFG or XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)
    #[arg(long, value_name = "FILE")]
    pub cfg: Option<String>,
    /// write all logs in JSON
    #[arg(long)]
    pub log_json: bool,
    /// run all containers as the current user uid:gid
    #[arg(long)]
    pub as_me: bool,
    #[command(flatten)]
    pub language: LanguageArgs,
}

#[derive(Debug, Args)]
pub struct InputTemplateArgs {
    /// WDL document filename/URI
    #[arg(value_name = "WDL_URI")]
    pub uri: Option<String>,
    /// name of task (for WDL documents with multiple tasks & no workflow)
    #[arg(long, value_name = "TASK_NAME")]
    pub task: Option<String>,
    /// omit top-level workflow name prefix
    #[arg(long)]
    pub no_namespace: bool,
    /// instead of a template, describe every input (those of the calls too)
    /// and output as JSON: name, type, whether required, default expression
    /// and parameter_meta
    #[arg(long)]
    pub describe: bool,
    #[command(flatten)]
    pub language: LanguageArgs,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// WDL document filename/URI
    #[arg(value_name = "URI")]
    pub uri: String,
    /// Workflow inputs. For arrays repeat, key=value1 key=value2 ...
    #[arg(value_name = "input_key=value")]
    pub inputs: Vec<String>,

    /// Cromwell-style input JSON object, filename, or -
    #[arg(
        short = 'i',
        long = "input",
        value_name = "INPUT.json",
        help_heading = "input"
    )]
    pub input: Option<String>,
    /// explicitly set a string input to the empty string OR an array input to the empty array
    #[arg(long, value_name = "input_key", help_heading = "input")]
    pub empty: Vec<String>,
    /// explicitly set an optional input to None (to override a default)
    #[arg(long, value_name = "input_key", help_heading = "input")]
    pub none: Vec<String>,
    /// name of task to run (for WDL documents with multiple tasks & no workflow)
    #[arg(long, value_name = "TASK_NAME", help_heading = "input")]
    pub task: Option<String>,
    /// just print Cromwell-style input JSON to standard output, then exit
    #[arg(short = 'j', long, help_heading = "input")]
    pub json: bool,

    /// directory under which to create a timestamp-named subdirectory for this run
    #[arg(short = 'd', long, value_name = "DIR", help_heading = "output")]
    pub dir: Option<PathBuf>,
    /// upon failure, print error information JSON to standard output
    #[arg(long, help_heading = "output")]
    pub error_json: bool,
    /// write JSON output/error to specified file instead of standard output
    #[arg(short = 'o', value_name = "OUT.json", help_heading = "output")]
    pub output: Option<PathBuf>,

    /// increase logging detail & stream tasks' stderr
    #[arg(short = 'v', long, action = clap::ArgAction::Count, help_heading = "logging")]
    pub verbose: u8,
    /// disable colored logging and status bar on terminal (also set by NO_COLOR)
    #[arg(long, help_heading = "logging")]
    pub no_color: bool,
    /// write all logs in JSON
    #[arg(long, help_heading = "logging")]
    pub log_json: bool,
    /// start the run in the background and watch it in a terminal UI (quitting the UI or
    /// losing the terminal leaves the run going; reattach with `ugc-wdl tui`)
    #[arg(long, help_heading = "output")]
    pub tui: bool,
    /// check the configuration, document and inputs, then print the calls the
    /// workflow would make and what each waits on, and stop without running
    /// anything (`--dry-run=dot` prints a Graphviz graph instead)
    #[arg(
        long,
        value_name = "FORMAT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "text",
        value_parser = ["text", "dot"],
        conflicts_with = "tui",
        help_heading = "output"
    )]
    pub dry_run: Option<String>,
    /// when the run ends, write report.html (timeline and resource usage) and trace.tsv in
    /// the run directory (also `ugc-wdl report RUN_DIR`)
    #[arg(long, help_heading = "output")]
    pub report: bool,
    /// also write the log to this file
    #[arg(short = 'e', value_name = "ERR.json", hide = true)]
    pub stderr_file: Option<PathBuf>,

    /// configuration file to load (in preference to MINIWDL_CFG or XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)
    #[arg(long, value_name = "FILE", help_heading = "configuration")]
    pub cfg: Option<PathBuf>,
    /// maximum number of tasks to run at once ([scheduler] task_concurrency)
    #[arg(short = '@', value_name = "N", hide = true)]
    pub max_tasks: Option<i64>,
    /// cap on each task's runtime.cpu ([task_runtime] cpu_max)
    #[arg(long, value_name = "N", hide = true)]
    pub runtime_cpu_max: Option<i64>,
    /// cap on each task's runtime.memory ([task_runtime] memory_max)
    #[arg(long, value_name = "N", hide = true, allow_hyphen_values = true)]
    pub runtime_memory_max: Option<String>,
    /// default runtime settings for all tasks (JSON filename or literal object)
    #[arg(long, value_name = "JSON", help_heading = "configuration")]
    pub runtime_defaults: Option<String>,
    /// override any configuration enabling cache lookup for call outputs & downloaded files
    #[arg(long, help_heading = "configuration")]
    pub no_cache: bool,
    /// environment variable to pass through to [or set outright in] all task environments
    #[arg(long, value_name = "VARNAME[=VALUE]", help_heading = "configuration")]
    pub env: Vec<String>,
    /// copy input files for each task and mount them read/write
    #[arg(long, help_heading = "configuration")]
    pub copy_input_files: bool,
    /// copy input files only for specifically named task (can supply multiple times)
    #[arg(long, value_name = "TASK_NAME", help_heading = "configuration")]
    pub copy_input_files_for: Vec<String>,
    /// run all containers as the invoking user uid:gid
    #[arg(long, help_heading = "configuration")]
    pub as_me: bool,

    #[command(flatten)]
    pub language: LanguageArgs,
}

#[derive(Debug, Args)]
pub struct CleanupArgs {
    /// directory of runs (default: the current directory)
    #[arg(value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// how many of the newest successful runs to keep
    #[arg(long, value_name = "N", default_value_t = 1)]
    pub keep: usize,
    /// also keep the files the call cache's entries use, so that they stay valid
    #[arg(long)]
    pub keep_cached: bool,
    /// configuration file, for the call cache's directory (in preference to MINIWDL_CFG or
    /// XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)
    #[arg(long, value_name = "FILE")]
    pub cfg: Option<PathBuf>,
    /// only show what would be deleted
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// delete without asking
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ReportArgs {
    /// run directory (default: the latest run, _LAST, in the current directory)
    #[arg(value_name = "RUN_DIR")]
    pub dir: Option<PathBuf>,
    /// where to write the HTML report (default: RUN_DIR/report.html)
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// where to write the trace table (default: RUN_DIR/trace.tsv)
    #[arg(long, value_name = "FILE")]
    pub trace: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct TuiArgs {
    /// run directory (default: the latest run, _LAST, in the current directory)
    #[arg(value_name = "RUN_DIR")]
    pub dir: Option<PathBuf>,
    /// disable colors (also set by NO_COLOR)
    #[arg(long)]
    pub no_color: bool,
    /// draw one screen of COLSxROWS on standard output and exit (for testing;
    /// with colors, as ANSI escapes)
    #[arg(long, value_name = "COLSxROWS", hide = true)]
    pub snapshot: Option<String>,
    /// with --snapshot, keys to press first (`<Enter>`, `<Esc>`, `<C-d>`, `<Down>`... for
    /// special keys)
    #[arg(long, value_name = "KEYS", hide = true, allow_hyphen_values = true)]
    pub keys: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("ugc-wdl").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn run_accepts_miniwdl_invocations() {
        let cli = parse(&[
            "run",
            "hello.wdl",
            "who=Alyssa",
            "names=a",
            "-i",
            "inputs.json",
            "names=b",
            "--verbose",
            "-v",
            "--dir",
            "runs/.",
            "--cfg",
            "my.cfg",
            "--env",
            "TMPDIR",
            "--env",
            "FOO=bar",
            "--no-quant-check",
            "-p",
            "lib",
            "-o",
            "out.json",
            "--copy-input-files-for",
            "align",
            "--none",
            "opt",
            "--empty",
            "names2",
        ]);
        let Command::Run(run) = cli.command else {
            panic!("expected run");
        };
        assert_eq!(run.uri, "hello.wdl");
        assert_eq!(run.inputs, ["who=Alyssa", "names=a", "names=b"]);
        assert_eq!(run.input.as_deref(), Some("inputs.json"));
        assert_eq!(run.verbose, 2);
        assert_eq!(run.dir, Some(PathBuf::from("runs/.")));
        assert_eq!(run.env, ["TMPDIR", "FOO=bar"]);
        assert!(run.language.no_quant_check);
        assert_eq!(run.language.path, [PathBuf::from("lib")]);
        assert_eq!(run.output, Some(PathBuf::from("out.json")));
        assert_eq!(run.copy_input_files_for, ["align"]);
        assert_eq!(run.none, ["opt"]);
        assert_eq!(run.empty, ["names2"]);
    }

    #[test]
    fn check_and_input_template() {
        let cli = parse(&[
            "check",
            "--strict",
            "--suppress",
            "StringCoercion",
            "a.wdl",
            "b.wdl",
        ]);
        let Command::Check(check) = cli.command else {
            panic!("expected check");
        };
        assert_eq!(check.uris, ["a.wdl", "b.wdl"]);
        assert!(check.strict);

        for name in ["input-template", "input_template"] {
            let cli = parse(&[name, "--task", "t", "--no-namespace", "a.wdl"]);
            let Command::InputTemplate(template) = cli.command else {
                panic!("expected input-template");
            };
            assert!(!template.describe);
        }
    }

    #[test]
    fn eval_takes_declarations_then_an_expression() {
        let cli = parse(&[
            "eval",
            "-t",
            "-v",
            "1.0",
            "Int n = 42",
            "-1",
            "--no-quant-check",
        ]);
        let Command::Eval(eval) = cli.command else {
            panic!("expected eval");
        };
        assert_eq!(eval.args, ["Int n = 42", "-1"]);
        assert_eq!(eval.wdl_version, "1.0");
        assert!(eval.report_type);
        assert!(eval.language.no_quant_check);

        let Command::Eval(eval) = parse(&["eval", "1"]).command else {
            panic!("expected eval");
        };
        assert_eq!(eval.wdl_version, "development", "the default version");
    }

    #[test]
    fn check_requires_a_document() {
        let err = Cli::try_parse_from(["ugc-wdl", "check"]).unwrap_err();
        // argparse and clap both exit with status 2 on usage errors.
        assert_eq!(err.exit_code(), 2);
    }
}
