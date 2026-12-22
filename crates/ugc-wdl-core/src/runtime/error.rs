//! Errors from running tasks and workflows, and the error JSON miniwdl reports
//! for them (`WDL.runtime.error`).

use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;
use ugc_wdl_lang::value::{EvalError, EvalErrorKind};

/// A position in a WDL document, as error JSON reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePos {
    /// The URI the document was loaded from, as given (miniwdl's `pos.uri`).
    pub uri: String,
    pub abspath: String,
    pub line: u32,
    pub column: u32,
}

impl SourcePos {
    fn json(&self) -> Json {
        Json::Object(vec![
            ("source".into(), Json::Str(self.abspath.clone())),
            ("line".into(), Json::Int(self.line.into())),
            ("column".into(), Json::Int(self.column.into())),
        ])
    }
}

/// The task or workflow a [`Class::RunFailed`] error is about.
#[derive(Debug, Clone)]
pub struct Exe {
    pub task: bool,
    pub name: String,
    pub pos: SourcePos,
}

/// miniwdl's exception classes.
#[derive(Debug, Clone)]
pub enum Class {
    Input,
    Eval,
    OutOfBounds,
    EmptyArray,
    NullValue,
    Runtime,
    CommandFailed {
        exit_status: i64,
        stderr_file: String,
        stdout_file: String,
    },
    /// Termination by a signal or a cancel request; `quiet` when it's a side
    /// effect of an earlier failure.
    Terminated {
        quiet: bool,
    },
    Interrupted,
    Output,
    DownloadFailed,
    RunFailed {
        exe: Exe,
        run_id: String,
        run_dir: String,
    },
    /// A Python exception that isn't one of miniwdl's own, by class name.
    Other(&'static str),
}

/// An error, with the cause it wraps (Python's `raise ... from ...`). Its fields
/// are those of [`ErrorInfo`], boxed to keep `Result`s small.
#[derive(Debug, Clone)]
pub struct RunError(Box<ErrorInfo>);

#[derive(Debug, Clone)]
pub struct ErrorInfo {
    pub class: Class,
    /// `str(exception)`
    pub message: String,
    /// Where an `EvalError` arose.
    pub pos: Option<SourcePos>,
    /// The workflow node being processed (miniwdl's `job_id` attribute).
    pub job_id: Option<String>,
    /// Extra fields for the error JSON (miniwdl's `more_info`).
    pub more_info: Vec<(String, Json)>,
    pub cause: Option<Box<RunError>>,
}

impl std::ops::Deref for RunError {
    type Target = ErrorInfo;

    fn deref(&self) -> &ErrorInfo {
        &self.0
    }
}

impl std::ops::DerefMut for RunError {
    fn deref_mut(&mut self) -> &mut ErrorInfo {
        &mut self.0
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RunError {}

pub type Result<T> = std::result::Result<T, RunError>;

impl RunError {
    pub fn new(class: Class, message: impl Into<String>) -> RunError {
        RunError(Box::new(ErrorInfo {
            class,
            message: message.into(),
            pos: None,
            job_id: None,
            more_info: Vec::new(),
            cause: None,
        }))
    }

    /// The error's fields.
    pub fn into_info(self) -> ErrorInfo {
        *self.0
    }

    /// Python's exception for an error from the system about the file at
    /// `path`: an `OSError` or its subclass for the error, with its message.
    pub fn os(e: &std::io::Error, path: &str) -> RunError {
        RunError::new(Class::Other(py::os_error_class(e)), py::os_error(e, path))
    }

    /// As [`RunError::os`], for an error about two files (a link or a rename
    /// from one to the other).
    pub fn os_from_to(e: &std::io::Error, from: &str, to: &str) -> RunError {
        RunError::new(
            Class::Other(py::os_error_class(e)),
            py::os_error_from_to(e, from, to),
        )
    }

    /// As [`RunError::os`], where no one file is to be named.
    pub fn os_without_path(e: &std::io::Error) -> RunError {
        RunError::new(
            Class::Other(py::os_error_class(e)),
            py::os_error_without_path(e),
        )
    }

    pub fn input(message: impl Into<String>) -> RunError {
        RunError::new(Class::Input, message)
    }

    pub fn runtime(message: impl Into<String>) -> RunError {
        RunError::new(Class::Runtime, message)
    }

    pub fn output(message: impl Into<String>) -> RunError {
        RunError::new(Class::Output, message)
    }

    pub fn terminated(quiet: bool) -> RunError {
        RunError::new(Class::Terminated { quiet }, "")
    }

    pub fn interrupted(message: impl Into<String>) -> RunError {
        RunError::new(Class::Interrupted, message)
    }

    pub fn command_failed(exit_status: i64, stderr_file: &str, stdout_file: &str) -> RunError {
        let oom_hint = if exit_status == 137 {
            ", a possible indication that it ran out of memory"
        } else {
            ""
        };
        RunError::new(
            Class::CommandFailed {
                exit_status,
                stderr_file: stderr_file.to_string(),
                stdout_file: stdout_file.to_string(),
            },
            format!("task command failed with exit status {exit_status}{oom_hint}"),
        )
    }

    /// `RunFailed(exe, run_id, run_dir) from cause`
    pub fn run_failed(exe: Exe, run_id: &str, run_dir: &str, cause: RunError) -> RunError {
        let message = format!(
            "{} {} ({} Ln {} Col {}) failed",
            if exe.task { "task" } else { "workflow" },
            exe.name,
            exe.pos.uri,
            exe.pos.line,
            exe.pos.column
        );
        let mut e = RunError::new(
            Class::RunFailed {
                exe,
                run_id: run_id.to_string(),
                run_dir: run_dir.to_string(),
            },
            message,
        );
        e.cause = Some(Box::new(cause));
        e
    }

    /// An error from evaluating WDL in the document at `doc`.
    pub fn from_eval(e: EvalError, doc: &SourcePos) -> RunError {
        let class = match e.kind {
            EvalErrorKind::Eval => Class::Eval,
            EvalErrorKind::OutOfBounds => Class::OutOfBounds,
            EvalErrorKind::EmptyArray => Class::EmptyArray,
            EvalErrorKind::NullValue => Class::NullValue,
            EvalErrorKind::Input => Class::Input,
            EvalErrorKind::Runtime => Class::Runtime,
            EvalErrorKind::Output => Class::Output,
            EvalErrorKind::Python => Class::Other("Exception"),
            EvalErrorKind::FileNotFound => Class::Other("FileNotFoundError"),
        };
        let mut error = RunError::new(class, e.message);
        error.pos = e.pos.map(|p| SourcePos {
            uri: doc.uri.clone(),
            abspath: doc.abspath.clone(),
            line: p.line,
            column: p.column,
        });
        error
    }

    pub fn with_job(mut self, job_id: &str) -> RunError {
        self.job_id = Some(job_id.to_string());
        self
    }

    /// Set the job ID unless the error already has one (as a Python attribute set
    /// by the innermost handler stays set).
    pub fn or_job(mut self, job_id: &str) -> RunError {
        if self.job_id.is_none() {
            self.job_id = Some(job_id.to_string());
        }
        self
    }

    /// The Python class name.
    pub fn class_name(&self) -> &'static str {
        match &self.class {
            Class::Input => "InputError",
            Class::Eval => "EvalError",
            Class::OutOfBounds => "OutOfBounds",
            Class::EmptyArray => "EmptyArray",
            Class::NullValue => "NullValue",
            Class::Runtime => "RuntimeError",
            Class::CommandFailed { .. } => "CommandFailed",
            Class::Terminated { .. } => "Terminated",
            Class::Interrupted => "Interrupted",
            Class::Output => "OutputError",
            Class::DownloadFailed => "DownloadFailed",
            Class::RunFailed { .. } => "RunFailed",
            Class::Other(name) => name,
        }
    }

    pub fn is_terminated(&self) -> bool {
        matches!(self.class, Class::Terminated { .. })
    }

    pub fn is_quiet(&self) -> bool {
        matches!(self.class, Class::Terminated { quiet: true })
    }

    /// Follow the causes of `RunFailed` errors to the error that set them off.
    pub fn root_cause(&self) -> &RunError {
        let mut e = self;
        while let (Class::RunFailed { .. }, Some(cause)) = (&e.class, &e.cause) {
            e = cause;
        }
        e
    }

    /// The run directory of a `RunFailed` error.
    pub fn run_dir(&self) -> Option<&str> {
        match &self.class {
            Class::RunFailed { run_dir, .. } => Some(run_dir),
            _ => None,
        }
    }

    /// The run ID of a `RunFailed` error.
    pub fn run_id(&self) -> Option<&str> {
        match &self.class {
            Class::RunFailed { run_id, .. } => Some(run_id),
            _ => None,
        }
    }

    /// miniwdl's `error_json(exn)`, as a list of members in order.
    pub fn json(&self) -> Vec<(String, Json)> {
        let mut info: Vec<(String, Json)> =
            vec![("error".into(), Json::Str(self.class_name().into()))];
        let mut pos: Option<&SourcePos> = None;
        match &self.class {
            Class::RunFailed {
                exe,
                run_id,
                run_dir,
            } => {
                pos = Some(&exe.pos);
                info.push((
                    if exe.task { "task" } else { "workflow" }.into(),
                    Json::Str(exe.name.clone()),
                ));
                info.push(("run".into(), Json::Str(run_id.clone())));
                info.push(("dir".into(), Json::Str(run_dir.clone())));
                // follow the causes to the original error
                let mut from = self;
                let mut from_run = run_id;
                let mut from_dir = run_dir;
                let mut from_pos = &exe.pos;
                while let Class::RunFailed {
                    exe,
                    run_id,
                    run_dir,
                } = &from.class
                {
                    from_pos = &exe.pos;
                    from_dir = run_dir;
                    from_run = run_id;
                    match &from.cause {
                        Some(cause) => from = cause,
                        None => break,
                    }
                    if let Some(p) = &from.pos {
                        from_pos = p;
                    }
                }
                if !std::ptr::eq(from, self) {
                    let mut cause = from.json();
                    set(&mut cause, "run", Json::Str(from_run.clone()));
                    set(&mut cause, "dir", Json::Str(from_dir.clone()));
                    set(&mut cause, "pos", from_pos.json());
                    info.push(("cause".into(), Json::Object(cause)));
                }
            }
            Class::CommandFailed {
                exit_status,
                stderr_file,
                stdout_file,
            } => {
                info.push(("exit_status".into(), Json::Int(*exit_status)));
                info.push(("stderr_file".into(), Json::Str(stderr_file.clone())));
                info.push(("stdout_file".into(), Json::Str(stdout_file.clone())));
            }
            _ => {
                if !self.message.is_empty() {
                    info.push(("message".into(), Json::Str(self.message.clone())));
                }
            }
        }
        if let Some(job) = &self.job_id {
            info.push(("node".into(), Json::Str(job.clone())));
        }
        if let Some(p) = pos.or(self.pos.as_ref()) {
            info.push(("pos".into(), p.json()));
        }
        for (k, v) in &self.more_info {
            if !info.iter().any(|(n, _)| n == k) {
                info.push((k.clone(), v.clone()));
            }
        }
        info
    }
}

/// Python's `d[k] = v` on an insertion-ordered dict.
fn set(items: &mut Vec<(String, Json)>, k: &str, v: Json) {
    match items.iter_mut().find(|(n, _)| n == k) {
        Some(slot) => slot.1 = v,
        None => items.push((k.to_string(), v)),
    }
}

/// An error from the system with the path it's about (see
/// [`super::fs::at`]).
impl From<(std::io::Error, String)> for RunError {
    fn from((e, path): (std::io::Error, String)) -> RunError {
        RunError::os(&e, &path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(line: u32) -> SourcePos {
        SourcePos {
            uri: "w.wdl".into(),
            abspath: "/src/w.wdl".into(),
            line,
            column: 1,
        }
    }

    #[test]
    fn run_failed_json_names_the_original_error() {
        let failed = RunError::command_failed(1, "/r/call-t/stderr.txt", "/r/call-t/stdout.txt");
        let task = RunError::run_failed(
            Exe {
                task: true,
                name: "t".into(),
                pos: pos(3),
            },
            "call-t",
            "/r/call-t",
            failed,
        );
        let wf = RunError::run_failed(
            Exe {
                task: false,
                name: "w".into(),
                pos: pos(10),
            },
            "w",
            "/r",
            task,
        );
        assert_eq!(wf.message, "workflow w (w.wdl Ln 10 Col 1) failed");
        let j = Json::Object(wf.json()).dumps(None);
        assert_eq!(
            j,
            r#"{"error": "RunFailed", "workflow": "w", "run": "w", "dir": "/r", "cause": {"error": "CommandFailed", "exit_status": 1, "stderr_file": "/r/call-t/stderr.txt", "stdout_file": "/r/call-t/stdout.txt", "run": "call-t", "dir": "/r/call-t", "pos": {"source": "/src/w.wdl", "line": 3, "column": 1}}, "pos": {"source": "/src/w.wdl", "line": 10, "column": 1}}"#
        );
        assert_eq!(wf.root_cause().class_name(), "CommandFailed");
    }

    #[test]
    fn eval_errors_report_their_position_and_node() {
        let e = RunError::from_eval(
            EvalError::eval(
                ugc_wdl_lang::Pos {
                    line: 5,
                    column: 7,
                    end_line: 5,
                    end_column: 9,
                },
                "division by zero",
            ),
            &pos(1),
        )
        .with_job("decl-x");
        let j = Json::Object(e.json()).dumps(None);
        assert_eq!(
            j,
            r#"{"error": "EvalError", "message": "division by zero", "node": "decl-x", "pos": {"source": "/src/w.wdl", "line": 5, "column": 7}}"#
        );
    }
}
