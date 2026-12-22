//! Logging as miniwdl does it: dotted logger names (`wdl.w:hello.t:call-greet`),
//! miniwdl's extra levels (VERBOSE, NOTICE), structured messages
//! (`message :: key: json, ...`), and log files that collect the records of one
//! logger and its descendants (`workflow.log`, `task.log`).

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::rc::Rc;

use ugc_wdl_lang::json::Json;

use super::fs::{LocalTime, epoch_seconds};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = 10,
    Verbose = 15,
    Info = 20,
    Notice = 25,
    Warning = 30,
    Error = 40,
    Critical = 50,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Verbose => "VERBOSE",
            Level::Info => "INFO",
            Level::Notice => "NOTICE",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
            Level::Critical => "CRITICAL",
        }
    }

    /// The ANSI style coloredlogs gives the level on a terminal, as miniwdl
    /// configures it.
    fn style(self) -> &'static str {
        match self {
            Level::Debug => "\x1b[38;5;242m",
            Level::Verbose => "\x1b[34m",
            Level::Info => "",
            Level::Notice => "\x1b[1;32m",
            Level::Warning => "\x1b[1;33m",
            Level::Error | Level::Critical => "\x1b[1;31m",
        }
    }
}

/// A log message: text, and for miniwdl's `StructuredLogMessage`, named JSON
/// values.
#[derive(Debug, Clone)]
pub struct Msg {
    pub text: String,
    pub fields: Option<Vec<(String, Json)>>,
}

impl Msg {
    pub fn plain(text: impl Into<String>) -> Msg {
        Msg {
            text: text.into(),
            fields: None,
        }
    }

    pub fn structured(text: impl Into<String>, fields: Vec<(String, Json)>) -> Msg {
        Msg {
            text: text.into(),
            fields: Some(fields),
        }
    }

    pub fn with(mut self, key: &str, value: impl ToJson) -> Msg {
        self.fields
            .get_or_insert_with(Vec::new)
            .push((key.to_string(), value.to_json()));
        self
    }

    /// The text form, `message :: key: json, ...` for structured messages.
    pub fn render(&self) -> String {
        match &self.fields {
            None => self.text.clone(),
            Some(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", v.dumps(None)))
                    .collect();
                format!("{} :: {}", self.text, parts.join(", "))
            }
        }
    }
}

impl From<&str> for Msg {
    fn from(s: &str) -> Msg {
        Msg::plain(s)
    }
}

impl From<String> for Msg {
    fn from(s: String) -> Msg {
        Msg::plain(s)
    }
}

/// A structured log message: `msg!("text", key = value, ...)`.
#[macro_export]
macro_rules! msg {
    ($text:expr) => {
        $crate::runtime::log::Msg::structured($text, vec![])
    };
    ($text:expr, $($key:ident = $value:expr),+ $(,)?) => {
        $crate::runtime::log::Msg::structured(
            $text,
            vec![$((
                stringify!($key).trim_start_matches("r#").to_string(),
                $crate::runtime::log::ToJson::to_json(&$value),
            )),+],
        )
    };
}

/// Values that log messages can carry.
pub trait ToJson {
    fn to_json(&self) -> Json;
}

impl ToJson for Json {
    fn to_json(&self) -> Json {
        self.clone()
    }
}
impl ToJson for str {
    fn to_json(&self) -> Json {
        Json::Str(self.to_string())
    }
}
impl ToJson for String {
    fn to_json(&self) -> Json {
        Json::Str(self.clone())
    }
}
impl ToJson for bool {
    fn to_json(&self) -> Json {
        Json::Bool(*self)
    }
}
impl ToJson for f64 {
    fn to_json(&self) -> Json {
        Json::Float(*self)
    }
}
macro_rules! int_to_json {
    ($($t:ty),*) => {$(
        impl ToJson for $t {
            fn to_json(&self) -> Json {
                Json::Int(*self as i64)
            }
        }
    )*};
}
int_to_json!(i32, i64, u32, u64, usize);
impl<T: ToJson + ?Sized> ToJson for &T {
    fn to_json(&self) -> Json {
        (**self).to_json()
    }
}
impl<T: ToJson> ToJson for Option<T> {
    fn to_json(&self) -> Json {
        self.as_ref().map_or(Json::Null, ToJson::to_json)
    }
}
impl<T: ToJson> ToJson for Vec<T> {
    fn to_json(&self) -> Json {
        Json::Array(self.iter().map(ToJson::to_json).collect())
    }
}
impl<T: ToJson> ToJson for [T] {
    fn to_json(&self) -> Json {
        Json::Array(self.iter().map(ToJson::to_json).collect())
    }
}

struct FileSink {
    id: u64,
    prefix: String,
    file: File,
    json: bool,
}

/// Where log records go: standard error at the configured level, and the open
/// log files.
pub struct Hub {
    pub level: Level,
    json: bool,
    color: bool,
    files: RefCell<Vec<FileSink>>,
    next_id: Cell<u64>,
    /// Set by the first record at ERROR or above (for the exit summary).
    pub errors: Cell<bool>,
}

impl Hub {
    /// Records below `level` are dropped everywhere; `json` writes standard
    /// error as JSON lines; color is used when standard error is a terminal and
    /// `no_color` isn't set.
    pub fn new(level: Level, json: bool, no_color: bool) -> Rc<Hub> {
        let color = !json && !no_color && std::io::stderr().is_terminal();
        Rc::new(Hub {
            level,
            json,
            color,
            files: RefCell::new(Vec::new()),
            next_id: Cell::new(0),
            errors: Cell::new(false),
        })
    }

    pub fn logger(self: &Rc<Hub>, name: impl Into<String>) -> Logger {
        Logger {
            hub: self.clone(),
            name: name.into(),
        }
    }

    fn emit(&self, name: &str, level: Level, msg: &Msg) {
        if level < self.level {
            return;
        }
        if level >= Level::Error {
            self.errors.set(true);
        }
        let now = LocalTime::now();
        let text = format!(
            "{} {name} {} {}",
            now.log_format(),
            level.name(),
            msg.render()
        );
        let mut json_line = None;
        let mut json = || {
            json_line
                .get_or_insert_with(|| json_record(name, level, msg).dumps(None))
                .clone()
        };
        {
            let mut err = std::io::stderr().lock();
            let line = if self.json {
                json()
            } else if self.color {
                format!(
                    "\x1b[34m{}\x1b[0m \x1b[35m{name}\x1b[0m {}{}\x1b[0m",
                    now.log_format(),
                    level.style(),
                    msg.render()
                )
            } else {
                text.clone()
            };
            let _ = writeln!(err, "{line}");
        }
        for sink in self.files.borrow_mut().iter_mut() {
            if sink.prefix.is_empty()
                || name == sink.prefix
                || (name.starts_with(&sink.prefix)
                    && name.as_bytes().get(sink.prefix.len()) == Some(&b'.'))
            {
                let line = if sink.json { json() } else { text.clone() };
                let _ = writeln!(sink.file, "{line}");
            }
        }
    }

    fn add_file(&self, prefix: &str, path: &str, json: bool) -> std::io::Result<LogFile> {
        let file = File::options().create(true).append(true).open(path)?;
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.files.borrow_mut().push(FileSink {
            id,
            prefix: prefix.to_string(),
            file,
            json,
        });
        Ok(LogFile(id))
    }

    /// Stop writing to a log file.
    pub fn close(&self, file: LogFile) {
        self.files.borrow_mut().retain(|s| s.id != file.0);
    }
}

fn json_record(name: &str, level: Level, msg: &Msg) -> Json {
    let mut members = vec![
        (
            "timestamp".to_string(),
            Json::Float((epoch_seconds() * 1000.0).round() / 1000.0),
        ),
        ("source".to_string(), Json::Str(name.to_string())),
        ("level".to_string(), Json::Str(level.name().to_string())),
        ("levelno".to_string(), Json::Int(level as i64)),
        ("message".to_string(), Json::Str(msg.text.clone())),
    ];
    for (k, v) in msg.fields.iter().flatten() {
        if !members.iter().any(|(n, _)| n == k) {
            members.push((k.clone(), v.clone()));
        }
    }
    Json::Object(members)
}

/// An open log file, to [close](Hub::close) when its run finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogFile(u64);

/// A named logger.
#[derive(Clone)]
pub struct Logger {
    hub: Rc<Hub>,
    pub name: String,
}

impl Logger {
    pub fn child(&self, suffix: &str) -> Logger {
        Logger {
            hub: self.hub.clone(),
            name: format!("{}.{suffix}", self.name),
        }
    }

    pub fn hub(&self) -> &Rc<Hub> {
        &self.hub
    }

    pub fn enabled(&self, level: Level) -> bool {
        level >= self.hub.level
    }

    /// Also write this logger's records, and its descendants', to `path`.
    pub fn add_file(&self, path: &str, json: bool) -> std::io::Result<LogFile> {
        self.hub.add_file(&self.name, path, json)
    }

    pub fn log(&self, level: Level, msg: impl Into<Msg>) {
        self.hub.emit(&self.name, level, &msg.into());
    }
    pub fn debug(&self, msg: impl Into<Msg>) {
        self.log(Level::Debug, msg)
    }
    pub fn verbose(&self, msg: impl Into<Msg>) {
        self.log(Level::Verbose, msg)
    }
    pub fn info(&self, msg: impl Into<Msg>) {
        self.log(Level::Info, msg)
    }
    pub fn notice(&self, msg: impl Into<Msg>) {
        self.log(Level::Notice, msg)
    }
    pub fn warning(&self, msg: impl Into<Msg>) {
        self.log(Level::Warning, msg)
    }
    pub fn error(&self, msg: impl Into<Msg>) {
        self.log(Level::Error, msg)
    }
    pub fn critical(&self, msg: impl Into<Msg>) {
        self.log(Level::Critical, msg)
    }
}

/// A JSON value for logging a WDL value, abbreviated when large (miniwdl logs
/// `"(((large)))"` when the JSON text reaches 4 KiB).
pub fn abbreviated(j: Json) -> Json {
    if j.dumps(None).len() < 4096 {
        j
    } else {
        Json::Str("(((large)))".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_messages() {
        let m = msg!("task setup", name = "hello", line = 3u32, dir = Some("x"));
        assert_eq!(
            m.render(),
            r#"task setup :: name: "hello", line: 3, dir: "x""#
        );
        assert_eq!(Msg::plain("done").render(), "done");
        assert_eq!(msg!("done").render(), "done :: ");
        let m = msg!("r", r#from = "a", names = vec!["x".to_string()]);
        assert_eq!(m.render(), r#"r :: from: "a", names: ["x"]"#);
    }

    #[test]
    fn files_get_descendants_records() {
        let dir =
            std::env::temp_dir().join(format!("ugc-log-{}", super::super::fs::unique_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let hub = Hub::new(Level::Notice, false, true);
        let wf = hub.logger("wdl.w:hello");
        let task = wf.child("t:call-a");
        let other = hub.logger("wdl.w:hellox");
        let wf_log = dir.join("workflow.log").to_string_lossy().into_owned();
        let task_log = dir.join("task.log").to_string_lossy().into_owned();
        let f1 = wf.add_file(&wf_log, false).unwrap();
        let f2 = task.add_file(&task_log, false).unwrap();
        wf.notice("wf");
        task.notice(msg!("task", x = 1i64));
        task.info("filtered out");
        other.notice("unrelated");
        hub.close(f2);
        task.notice("after close");
        hub.close(f1);
        let wf_text = std::fs::read_to_string(&wf_log).unwrap();
        let task_text = std::fs::read_to_string(&task_log).unwrap();
        assert_eq!(wf_text.lines().count(), 3);
        assert!(wf_text.contains(" wdl.w:hello.t:call-a NOTICE task :: x: 1\n"));
        assert_eq!(task_text.lines().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
