//! Loading YAML as miniwdl loads input files: with ruamel.yaml's safe loader
//! (`YAML(typ="safe", pure=True).load(text)`), ported from ruamel.yaml 0.19. That
//! is the reader's check for unprintable characters, the scanner, parser and
//! composer, the YAML 1.2 implicit resolver (or 1.1's, after a `%YAML 1.1`
//! directive) and the safe constructor, with ruamel.yaml's error messages.
//!
//! JSON is YAML, so this is also how miniwdl reads JSON input files, which differs
//! from `json.loads` in places: duplicate keys are errors, for one.
//!
//! The result is the Python object the loader constructs ([`Data`]).
//!
//! Integers are unbounded, as Python's are, and an alias may refer to a
//! collection it's inside (`&a [*a]`), making a recursive structure.
//!
//! Known differences: warnings ruamel.yaml prints (a reused anchor, a YAML 1.1
//! float without a dot) aren't printed; a `\u` escape of a lone surrogate is an
//! error, and an escaped surrogate pair is one character (Python keeps the two
//! surrogates); and collections nest at most 10,000 deep (deeper is a
//! `RecursionError`), which needs a big stack: ugc-wdl's main thread has
//! 256 MiB.

mod construct;
mod parser;
mod scanner;

pub use construct::{Data, Int, Obj, Time, Timestamp, Yaml};

/// A Python exception raised loading YAML: its class and message.
#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub class: &'static str,
    pub message: String,
}

impl Error {
    pub(crate) fn new(class: &'static str, message: impl Into<String>) -> Error {
        Error {
            class,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

/// Load the single YAML document in `text` (`None` if there's none), as
/// `YAML(typ="safe", pure=True).load(text)` does.
///
/// Like ruamel.yaml's, the composer and constructor recurse as deep as
/// collections nest (to 10,000 levels; deeper is a `RecursionError`), which
/// takes a bigger stack than a thread's usual one (ugc-wdl's has 256 MiB).
pub fn load(text: &str) -> Result<Yaml, Error> {
    let mut chars: Vec<char> = text.chars().collect();
    if let Some(i) = chars.iter().position(|&c| !printable(c)) {
        return Err(Error::new(
            "ReaderError",
            format!(
                "unacceptable character #x{:04x}: special characters are not allowed\n  \
                 in \"<unicode string>\", position {i}",
                chars[i] as u32
            ),
        ));
    }
    chars.push('\0');
    let mut parser = parser::Parser::new(&chars);
    let mut composer = construct::Composer::new(&chars);
    let root = composer.single_node(&mut parser)?;
    match root {
        Some(node) => composer.construct_document(node, &parser),
        None => Ok(composer.empty_document()),
    }
}

/// The reader's printable characters.
fn printable(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\x20'..='\x7e' | '\u{85}' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

/// A position in the text: the character index, line and column (from 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mark {
    pub index: usize,
    pub line: usize,
    pub column: usize,
}

const LINE_ENDS: &str = "\0\r\n\u{85}\u{2028}\u{2029}";

impl Mark {
    /// ruamel.yaml's `StringMark.__str__`: where, and the line with a caret.
    fn describe(&self, buf: &[char]) -> String {
        let pointer = self.index;
        let mut head = "";
        let mut start = pointer;
        while start > 0 && !LINE_ENDS.contains(buf[start - 1]) {
            start -= 1;
            if pointer - start > 36 {
                head = " ... ";
                start += 5;
                break;
            }
        }
        let mut tail = "";
        let mut end = pointer;
        while end < buf.len() && !LINE_ENDS.contains(buf[end]) {
            end += 1;
            if end - pointer > 36 {
                tail = " ... ";
                end -= 5;
                break;
            }
        }
        let snippet: String = buf[start..end].iter().collect();
        format!(
            "  in \"<unicode string>\", line {}, column {}:\n    {head}{snippet}{tail}\n{}^ (line: {})",
            self.line + 1,
            self.column + 1,
            " ".repeat(4 + pointer - start + head.len()),
            self.line + 1
        )
    }
}

/// A `MarkedYAMLError` of the class, as ruamel.yaml formats it.
pub(crate) struct Marked<'a> {
    pub context: Option<&'a str>,
    pub context_mark: Option<Mark>,
    pub problem: Option<&'a str>,
    pub problem_mark: Option<Mark>,
    /// Already dedented.
    pub note: Option<&'a str>,
}

impl Marked<'_> {
    pub fn problem(problem: &str, mark: Mark) -> Marked<'_> {
        Marked {
            context: None,
            context_mark: None,
            problem: Some(problem),
            problem_mark: Some(mark),
            note: None,
        }
    }

    pub fn error(&self, class: &'static str, buf: &[char]) -> Error {
        let mut lines: Vec<String> = Vec::new();
        if let Some(c) = self.context {
            lines.push(c.to_string());
        }
        if let Some(cm) = self.context_mark {
            let same = self.problem.is_some()
                && self
                    .problem_mark
                    .is_some_and(|pm| pm.line == cm.line && pm.column == cm.column);
            if !same {
                lines.push(cm.describe(buf));
            }
        }
        if let Some(p) = self.problem {
            lines.push(p.to_string());
        }
        if let Some(pm) = self.problem_mark {
            lines.push(pm.describe(buf));
        }
        if let Some(n) = self.note.filter(|n| !n.is_empty()) {
            lines.push(n.to_string());
        }
        Error::new(class, lines.join("\n"))
    }
}

/// Python's `repr` of one character.
pub(crate) fn char_repr(c: char) -> String {
    crate::py::repr(&c.to_string())
}

#[cfg(test)]
mod tests;
