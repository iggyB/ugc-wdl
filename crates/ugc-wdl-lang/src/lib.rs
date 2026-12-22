//! WDL front end for ugc-wdl, ported from miniwdl so that documents are accepted
//! and rejected exactly as `miniwdl` does.
//!
//! This covers parsing WDL 1.0 and 1.1 documents into a syntax tree (miniwdl's
//! `WDL/_grammar.py` and `WDL/_parser.py`), and loading them with their imports
//! into a type-checked tree ([`load`], miniwdl's `WDL.load` with `WDL/Tree.py`,
//! `WDL/Type.py`, `WDL/Expr.py` and the function signatures of `WDL/StdLib.py`).

pub mod ast;
mod check;
pub mod digest;
pub mod env;
pub mod error;
pub mod escapes;
pub mod eval;
pub mod http;
mod infer;
pub mod json;
mod lalr;
pub mod lint;
mod load;
mod parser;
pub mod py;
pub mod pyregex;
mod stdlib;
#[rustfmt::skip]
#[allow(clippy::all)]
mod tables;
mod transform;
pub mod typed;
pub mod types;
pub mod value;
pub mod yaml;

pub use check::{StandaloneChecker, task_runtime_info_type};
pub use error::{Error, ErrorKind, Errors, Pos};
pub use load::{
    ImportFailure, InvalidDocument, LoadError, LoadOptions, load, load_downloader, load_text,
    not_found_message, resolve_file_import,
};
pub use parser::{declared_version, parse_bound_decl, parse_document, parse_expr};

/// Decode a WDL source file the way miniwdl reads it (Python text mode): strict
/// UTF-8, with `\r\n` and lone `\r` line endings turned into `\n`.
pub fn source_text(bytes: &[u8]) -> Result<String, std::str::Utf8Error> {
    let text = std::str::from_utf8(bytes)?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// A WDL language version, as named in a document's `version` statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Version {
    Draft2,
    V1_0,
    V1_1,
    V1_2,
    Development,
}

impl Version {
    /// Versions in the order miniwdl lists them in errors.
    pub const ALL: [Version; 5] = [
        Version::Draft2,
        Version::V1_0,
        Version::V1_1,
        Version::Development,
        Version::V1_2,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Version::Draft2 => "draft-2",
            Version::V1_0 => "1.0",
            Version::V1_1 => "1.1",
            Version::V1_2 => "1.2",
            Version::Development => "development",
        }
    }

    pub fn from_name(name: &str) -> Option<Version> {
        Version::ALL.into_iter().find(|v| v.name() == name)
    }

    /// Words that can't be used as identifiers in this version.
    pub fn keywords(self) -> &'static [&'static str] {
        const DRAFT2: &[&str] = &[
            "Array",
            "File",
            "Float",
            "Int",
            "Map",
            "None",
            "Pair",
            "String",
            "as",
            "call",
            "command",
            "else",
            "false",
            "if",
            "import",
            "input",
            "left",
            "meta",
            "object",
            "output",
            "parameter_meta",
            "right",
            "runtime",
            "scatter",
            "task",
            "then",
            "true",
            "workflow",
        ];
        const V1: &[&str] = &[
            "Array",
            "File",
            "Float",
            "Int",
            "Map",
            "None",
            "Pair",
            "String",
            "as",
            "call",
            "command",
            "else",
            "false",
            "if",
            "import",
            "input",
            "left",
            "meta",
            "object",
            "output",
            "parameter_meta",
            "right",
            "runtime",
            "scatter",
            "task",
            "then",
            "true",
            "workflow",
            "alias",
            "struct",
        ];
        const V1_2: &[&str] = &[
            "Array",
            "File",
            "Float",
            "Int",
            "Map",
            "None",
            "Pair",
            "String",
            "as",
            "call",
            "command",
            "else",
            "false",
            "if",
            "import",
            "input",
            "left",
            "meta",
            "object",
            "output",
            "parameter_meta",
            "right",
            "runtime",
            "scatter",
            "task",
            "then",
            "true",
            "workflow",
            "alias",
            "struct",
            "Directory",
            "env",
            "hints",
            "requirements",
        ];
        match self {
            Version::Draft2 => DRAFT2,
            Version::V1_0 | Version::V1_1 => V1,
            Version::V1_2 | Version::Development => V1_2,
        }
    }

    pub fn is_keyword(self, word: &str) -> bool {
        self.keywords().contains(&word)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}
