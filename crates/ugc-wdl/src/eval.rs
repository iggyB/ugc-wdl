//! `ugc-wdl eval`: evaluate an isolated expression and print its value as JSON,
//! as `miniwdl eval` does.
//!
//! Declarations given before the expression are type-checked and evaluated in
//! turn, each seeing the ones before it. As in miniwdl, a declaration's value is
//! bound as evaluated, without coercion to the declared type, and files are
//! used where they are (`write_*()` write to `$TMPDIR`, or `/tmp`).
//!
//! Where miniwdl fails with a Python traceback (errors during evaluation), this
//! prints the error on one line and exits with status 1, as miniwdl does.

use std::io::Write;
use std::process::ExitCode;

use ugc_wdl_lang::eval::{Env, Evaluator, PlainFiles};
use ugc_wdl_lang::typed::{Expr, ExprKind, StringPart};
use ugc_wdl_lang::types::{TypeError, UNRESOLVED_STRUCT};
use ugc_wdl_lang::value::EvalError;
use ugc_wdl_lang::{
    Error, ErrorKind, Pos, StandaloneChecker, Version, parse_bound_decl, parse_expr,
};

use crate::check::Report;
use crate::cli::EvalArgs;

/// Syntax errors from the parser (rather than from building the syntax tree)
/// start with these, and miniwdl places them in `(buffer)`.
const PARSER_ERRORS: [&str; 3] = [
    "Unexpected token ",
    "Unexpected end-of-input",
    "No terminal matches ",
];

/// Where miniwdl says errors are: expressions are parsed in `(buffer)`, and
/// declarations in a document with no name.
const EXPR_URI: &str = "(buffer)";
const DECL_URI: &str = "";

pub fn eval(args: &EvalArgs) -> ExitCode {
    let version = match Version::from_name(&args.wdl_version) {
        Some(v @ (Version::V1_0 | Version::V1_1 | Version::V1_2 | Version::Development)) => v,
        Some(v) => {
            eprintln!("WDL version {v} is not supported yet");
            return ExitCode::from(2);
        }
        None => {
            let choices: Vec<&str> = Version::ALL.iter().map(|v| v.name()).collect();
            eprintln!(
                "unknown WDL version {}; choices: {}",
                args.wdl_version,
                choices.join(", ")
            );
            return ExitCode::from(2);
        }
    };
    let check_quant = !args.language.no_quant_check;
    let debug = args.language.debug;
    let (expr_text, decls) = args.args.split_last().expect("clap requires EXPR");

    let mut checker = StandaloneChecker::new(version, check_quant);
    let files = PlainFiles;
    let mut evaluator = Evaluator::new(version, &files);
    evaluator.check_quant = check_quant;
    let mut env = Env::new();
    for (i, text) in decls.iter().enumerate() {
        let decl = match parse_bound_decl(text, version) {
            Ok(d) => d,
            Err(e) => {
                let from_parser = PARSER_ERRORS.iter().any(|p| e.message.starts_with(p));
                let uri = if from_parser { EXPR_URI } else { DECL_URI };
                return invalid(&[e], uri, text, check_quant, debug);
            }
        };
        let mut decl = match checker.decl(&decl) {
            Ok(d) => d,
            Err(errors) => return invalid(&errors, DECL_URI, text, check_quant, debug),
        };
        let expr = decl.expr.as_mut().expect("declarations here have values");
        shift_lines(expr, (i as u32 + 1) * SOURCE_LINES);
        match evaluator.eval(expr, &env) {
            Ok(v) => env = env.bind(decl.name.clone(), v),
            Err(e) => return failed(&e, debug),
        }
    }

    let expr = match parse_expr(expr_text, version) {
        Ok(e) => e,
        Err(e) => return invalid(&[e], EXPR_URI, expr_text, check_quant, debug),
    };
    let expr = match checker.expr(&expr) {
        Ok(e) => e,
        Err(errors) => return invalid(&errors, EXPR_URI, expr_text, check_quant, debug),
    };
    let mut stdout = std::io::stdout().lock();
    if args.report_type {
        let _ = writeln!(stdout, "{}", expr.ty);
    }
    let json = match evaluator.eval(&expr, &env).and_then(|v| v.to_json()) {
        Ok(json) => json,
        Err(e) => {
            let _ = stdout.flush();
            return failed(&e, debug);
        }
    };
    let _ = writeln!(stdout, "{}", json.dumps(Some(2)));
    ExitCode::SUCCESS
}

/// Report parse or type errors as miniwdl's `print_error` does, with an excerpt of
/// the source when there's a single error.
fn invalid(errors: &[Error], uri: &str, source: &str, check_quant: bool, debug: bool) -> ExitCode {
    let mut report = Report::default();
    for error in errors {
        report.line(&format!(
            "({uri} Ln {} Col {}) {}",
            error.pos.line, error.pos.column, error.message
        ));
    }
    // an error of these kinds is a Python exception from miniwdl
    let fatal = errors.iter().any(|e| e.kind.is_fatal());
    let mut crashed = false;
    if let [error] = errors {
        if !fatal {
            report.excerpt(error, source);
            // deciding whether to suggest --no-quant-check, miniwdl fails with an
            // assertion if that means looking at the members of an unknown struct
            if let Some(m) = &error.mismatch {
                let unresolved = TypeError(Some(UNRESOLVED_STRUCT.to_string()));
                crashed = m.actual.check(&m.expected, false) == Err(unresolved);
            }
        } else if debug && error.kind == ErrorKind::OutOfBounds {
            // miniwdl's evaluation error while type-checking `[][i]`
            report.line(&format!("WDL.Error.OutOfBounds: {}", error.message));
        }
    }
    if crashed {
        let _ = std::io::stderr().write_all(report.text.as_bytes());
        return ExitCode::FAILURE;
    }
    if check_quant && report.quant_warning {
        report.line(
            "* Hint: for compatibility with older existing WDL code, try setting \
             --no-quant-check to relax quantifier validation rules.",
        );
    }
    let _ = std::io::stderr().write_all(report.text.as_bytes());
    ExitCode::from(if fatal { 1 } else { 2 })
}

/// Report an error during evaluation: the expression at fault and the message.
/// With `--debug`, a second line names miniwdl's exception class, as the last
/// line of its traceback does.
fn failed(e: &EvalError, debug: bool) -> ExitCode {
    match e.pos {
        Some(pos) => {
            // the error may be about a declaration's value, found evaluating a later
            // expression (see shift_lines)
            let uri = if pos.line < SOURCE_LINES {
                EXPR_URI
            } else {
                DECL_URI
            };
            let line = pos.line % SOURCE_LINES;
            eprintln!("({uri} Ln {line} Col {}) {}", pos.column, e.message)
        }
        None => eprintln!("{}", e.message),
    }
    if debug {
        eprintln!("WDL.Error.{}: {}", e.kind.name(), e.message);
    }
    ExitCode::FAILURE
}

/// Line numbers of the Nth declaration are offset by N times this, so that an
/// error about a value tells which text the expression that made it is in.
const SOURCE_LINES: u32 = 1 << 24;

/// Offset the line numbers of `e` and its subexpressions.
fn shift_lines(e: &mut Expr, by: u32) {
    let shift = |pos: &mut Pos| {
        pos.line += by;
        pos.end_line += by;
    };
    shift(&mut e.pos);
    match &mut e.kind {
        ExprKind::String(s) => {
            for part in &mut s.parts {
                if let StringPart::Placeholder(p) = part {
                    shift(&mut p.pos);
                    shift_lines(&mut p.expr, by);
                }
            }
        }
        ExprKind::Array(items) => items.iter_mut().for_each(|e| shift_lines(e, by)),
        ExprKind::Apply { args, .. } => args.iter_mut().for_each(|e| shift_lines(e, by)),
        ExprKind::Pair(a, b) => {
            shift_lines(a, by);
            shift_lines(b, by);
        }
        ExprKind::Map(entries) => {
            for (k, v) in entries {
                shift_lines(k, by);
                shift_lines(v, by);
            }
        }
        ExprKind::Struct { members, .. } => {
            members.iter_mut().for_each(|(_, e)| shift_lines(e, by));
        }
        ExprKind::IfThenElse(a, b, c) => {
            shift_lines(a, by);
            shift_lines(b, by);
            shift_lines(c, by);
        }
        ExprKind::Get { base, .. } => shift_lines(base, by),
        ExprKind::Boolean(_)
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Null
        | ExprKind::Ident { .. } => {}
    }
}
