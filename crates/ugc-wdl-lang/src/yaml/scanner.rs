//! ruamel.yaml's `Scanner` (with its `Reader`'s position keeping): the text to
//! tokens.

use std::collections::VecDeque;

use super::{Error, Mark, Marked, char_repr};

const THE_END: &str = "\n\0\r\u{85}\u{2028}\u{2029}";
const THE_END_SPACE_TAB: &str = " \n\0\t\r\u{85}\u{2028}\u{2029}";
const BREAKS: &str = "\r\n\u{85}\u{2028}\u{2029}";
const END_OR_SPACE: &str = "\0 \r\n\u{85}\u{2028}\u{2029}";

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DirectiveValue {
    None,
    /// The version, and its `repr()` (the numbers may be too big for `u64`).
    Yaml(u64, u64, String),
    Tag(String, String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    StreamStart,
    StreamEnd,
    Directive {
        name: String,
        value: DirectiveValue,
    },
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowMappingStart,
    FlowSequenceEnd,
    FlowMappingEnd,
    Key,
    Value,
    BlockEntry,
    FlowEntry,
    Alias(String),
    Anchor(String),
    Tag {
        handle: Option<String>,
        suffix: String,
    },
    Scalar {
        value: String,
        plain: bool,
        style: Option<char>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub kind: Kind,
    pub start: Mark,
    pub end: Mark,
}

impl Token {
    /// The token's name in error messages.
    pub fn id(&self) -> &'static str {
        match self.kind {
            Kind::StreamStart => "<stream start>",
            Kind::StreamEnd => "<stream end>",
            Kind::Directive { .. } => "<directive>",
            Kind::DocumentStart => "<document start>",
            Kind::DocumentEnd => "<document end>",
            Kind::BlockSequenceStart => "<block sequence start>",
            Kind::BlockMappingStart => "<block mapping start>",
            Kind::BlockEnd => "<block end>",
            Kind::FlowSequenceStart => "[",
            Kind::FlowMappingStart => "{",
            Kind::FlowSequenceEnd => "]",
            Kind::FlowMappingEnd => "}",
            Kind::Key => "?",
            Kind::Value => ":",
            Kind::BlockEntry => "-",
            Kind::FlowEntry => ",",
            Kind::Alias(_) => "<alias>",
            Kind::Anchor(_) => "<anchor>",
            Kind::Tag { .. } => "<tag>",
            Kind::Scalar { .. } => "<scalar>",
        }
    }
}

/// Where a simple key (one without `?`) may start.
#[derive(Debug, Clone)]
struct SimpleKey {
    token_number: usize,
    required: bool,
    index: usize,
    line: usize,
    column: usize,
    mark: Mark,
}

pub(crate) struct Scanner<'a> {
    /// The text, ending with `'\0'`.
    pub buf: &'a [char],
    ptr: usize,
    line: usize,
    column: usize,
    done: bool,
    flow_context: Vec<char>,
    tokens: VecDeque<Token>,
    tokens_taken: usize,
    indent: isize,
    indents: Vec<isize>,
    allow_simple_key: bool,
    /// By flow level, in insertion order (as a Python dict).
    possible_simple_keys: Vec<(usize, SimpleKey)>,
    /// From a `%YAML` directive.
    pub yaml_version: Option<(u64, u64)>,
    /// The `repr()` of the version of the last `%YAML` directive.
    pub yaml_version_repr: String,
}

type Result<T> = std::result::Result<T, Error>;

fn scanner_error(
    buf: &[char],
    context: Option<&str>,
    context_mark: Option<Mark>,
    problem: &str,
    mark: Mark,
) -> Error {
    Marked {
        context,
        context_mark,
        problem: Some(problem),
        problem_mark: Some(mark),
        note: None,
    }
    .error("ScannerError", buf)
}

impl<'a> Scanner<'a> {
    pub fn new(buf: &'a [char]) -> Scanner<'a> {
        let mut s = Scanner {
            buf,
            ptr: 0,
            line: 0,
            column: 0,
            done: false,
            flow_context: Vec::new(),
            tokens: VecDeque::new(),
            tokens_taken: 0,
            indent: -1,
            indents: Vec::new(),
            allow_simple_key: true,
            possible_simple_keys: Vec::new(),
            yaml_version: None,
            yaml_version_repr: String::new(),
        };
        let mark = s.mark();
        s.tokens.push_back(Token {
            kind: Kind::StreamStart,
            start: mark,
            end: mark,
        });
        s
    }

    /// The YAML version the document is processed as.
    pub fn processing_version(&self) -> (u64, u64) {
        self.yaml_version.unwrap_or((1, 2))
    }

    fn v11(&self) -> bool {
        self.processing_version() == (1, 1)
    }

    fn flow_level(&self) -> usize {
        self.flow_context.len()
    }

    // the reader

    fn peek(&self, i: usize) -> char {
        self.buf.get(self.ptr + i).copied().unwrap_or('\0')
    }

    fn ch(&self) -> char {
        self.peek(0)
    }

    fn prefix(&self, n: usize) -> String {
        let end = (self.ptr + n).min(self.buf.len());
        self.buf[self.ptr..end].iter().collect()
    }

    fn forward(&mut self, n: usize) {
        for _ in 0..n {
            let ch = self.buf[self.ptr];
            self.ptr += 1;
            if ch == '\n' || (ch == '\r' && self.buf.get(self.ptr) != Some(&'\n')) {
                self.line += 1;
                self.column = 0;
            } else if ch != '\u{feff}' {
                self.column += 1;
            }
        }
    }

    fn mark(&self) -> Mark {
        Mark {
            index: self.ptr,
            line: self.line,
            column: self.column,
        }
    }

    fn error(&self, context: Option<&str>, context_mark: Option<Mark>, problem: &str) -> Error {
        scanner_error(self.buf, context, context_mark, problem, self.mark())
    }

    // public methods

    fn fill(&mut self) -> Result<()> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        Ok(())
    }

    pub fn peek_token(&mut self) -> Result<Option<&Token>> {
        self.fill()?;
        Ok(self.tokens.front())
    }

    pub fn get_token(&mut self) -> Result<Option<Token>> {
        self.fill()?;
        let t = self.tokens.pop_front();
        if t.is_some() {
            self.tokens_taken += 1;
        }
        Ok(t)
    }

    /// Whether the next token is one the predicate accepts.
    pub fn check(&mut self, f: impl Fn(&Kind) -> bool) -> Result<bool> {
        Ok(self.peek_token()?.is_some_and(|t| f(&t.kind)))
    }

    // private methods

    fn need_more_tokens(&mut self) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        if self.tokens.is_empty() {
            return Ok(true);
        }
        self.stale_possible_simple_keys()?;
        Ok(self.next_possible_simple_key() == Some(self.tokens_taken))
    }

    fn fetch_more_tokens(&mut self) -> Result<()> {
        self.scan_to_next_token();
        self.stale_possible_simple_keys()?;
        self.unwind_indent(self.column as isize);
        let ch = self.ch();
        if ch == '\0' {
            return self.fetch_stream_end();
        }
        if ch == '%' && self.check_directive() {
            return self.fetch_directive();
        }
        if ch == '-' && self.check_document_start() {
            return self.fetch_document_indicator(Kind::DocumentStart);
        }
        if ch == '.' && self.check_document_end() {
            return self.fetch_document_indicator(Kind::DocumentEnd);
        }
        match ch {
            '[' => return self.fetch_flow_collection_start(Kind::FlowSequenceStart, '['),
            '{' => return self.fetch_flow_collection_start(Kind::FlowMappingStart, '{'),
            ']' => return self.fetch_flow_collection_end(Kind::FlowSequenceEnd),
            '}' => return self.fetch_flow_collection_end(Kind::FlowMappingEnd),
            ',' => return self.fetch_flow_entry(),
            _ => {}
        }
        if ch == '-' && self.check_block_entry() {
            return self.fetch_block_entry();
        }
        if ch == '?' && self.check_key() {
            return self.fetch_key();
        }
        if ch == ':' && self.check_value() {
            return self.fetch_value();
        }
        match ch {
            '*' => return self.fetch_anchor(true),
            '&' => return self.fetch_anchor(false),
            '!' => return self.fetch_tag(),
            '|' if self.flow_level() == 0 => return self.fetch_block_scalar('|'),
            '>' if self.flow_level() == 0 => return self.fetch_block_scalar('>'),
            '\'' => return self.fetch_flow_scalar('\''),
            '"' => return self.fetch_flow_scalar('"'),
            _ => {}
        }
        if self.check_plain() {
            return self.fetch_plain();
        }
        Err(self.error(
            Some("while scanning for the next token"),
            None,
            &format!(
                "found character {} that cannot start any token",
                char_repr(ch)
            ),
        ))
    }

    // simple keys

    fn next_possible_simple_key(&self) -> Option<usize> {
        self.possible_simple_keys
            .iter()
            .map(|(_, k)| k.token_number)
            .min()
    }

    fn stale_possible_simple_keys(&mut self) -> Result<()> {
        let mut i = 0;
        while i < self.possible_simple_keys.len() {
            let key = &self.possible_simple_keys[i].1;
            if key.line != self.line || self.ptr - key.index > 1024 {
                if key.required {
                    return Err(self.error(
                        Some("while scanning a simple key"),
                        Some(key.mark),
                        "could not find expected ':'",
                    ));
                }
                self.possible_simple_keys.remove(i);
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    fn save_possible_simple_key(&mut self) -> Result<()> {
        let required = self.flow_level() == 0 && self.indent == self.column as isize;
        if self.allow_simple_key {
            self.remove_possible_simple_key()?;
            let key = SimpleKey {
                token_number: self.tokens_taken + self.tokens.len(),
                required,
                index: self.ptr,
                line: self.line,
                column: self.column,
                mark: self.mark(),
            };
            self.possible_simple_keys.push((self.flow_level(), key));
        }
        Ok(())
    }

    fn remove_possible_simple_key(&mut self) -> Result<()> {
        let level = self.flow_level();
        if let Some(i) = self
            .possible_simple_keys
            .iter()
            .position(|(l, _)| *l == level)
        {
            let key = &self.possible_simple_keys[i].1;
            if key.required {
                return Err(self.error(
                    Some("while scanning a simple key"),
                    Some(key.mark),
                    "could not find expected ':'",
                ));
            }
            self.possible_simple_keys.remove(i);
        }
        Ok(())
    }

    fn take_possible_simple_key(&mut self) -> Option<SimpleKey> {
        let level = self.flow_level();
        let i = self
            .possible_simple_keys
            .iter()
            .position(|(l, _)| *l == level)?;
        Some(self.possible_simple_keys.remove(i).1)
    }

    // indentation

    fn unwind_indent(&mut self, column: isize) {
        if self.flow_level() > 0 {
            return;
        }
        while self.indent > column {
            let mark = self.mark();
            self.indent = self.indents.pop().unwrap_or(-1);
            self.push(Kind::BlockEnd, mark, mark);
        }
    }

    fn add_indent(&mut self, column: usize) -> bool {
        if self.indent < column as isize {
            self.indents.push(self.indent);
            self.indent = column as isize;
            return true;
        }
        false
    }

    fn push(&mut self, kind: Kind, start: Mark, end: Mark) {
        self.tokens.push_back(Token { kind, start, end });
    }

    /// Add a token of one character.
    fn push_char(&mut self, kind: Kind) {
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(kind, start, end);
    }

    // fetchers

    fn fetch_stream_end(&mut self) -> Result<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        self.possible_simple_keys.clear();
        let mark = self.mark();
        self.push(Kind::StreamEnd, mark, mark);
        self.done = true;
        Ok(())
    }

    fn fetch_directive(&mut self) -> Result<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_directive()?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_document_indicator(&mut self, kind: Kind) -> Result<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let start = self.mark();
        self.forward(3);
        let end = self.mark();
        self.push(kind, start, end);
        Ok(())
    }

    fn fetch_flow_collection_start(&mut self, kind: Kind, to_push: char) -> Result<()> {
        self.save_possible_simple_key()?;
        self.flow_context.push(to_push);
        self.allow_simple_key = true;
        self.push_char(kind);
        Ok(())
    }

    fn fetch_flow_collection_end(&mut self, kind: Kind) -> Result<()> {
        self.remove_possible_simple_key()?;
        self.flow_context.pop();
        self.allow_simple_key = false;
        self.push_char(kind);
        Ok(())
    }

    fn fetch_flow_entry(&mut self) -> Result<()> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        self.push_char(Kind::FlowEntry);
        Ok(())
    }

    fn fetch_block_entry(&mut self) -> Result<()> {
        if self.flow_level() == 0 {
            if !self.allow_simple_key {
                return Err(self.error(None, None, "sequence entries are not allowed here"));
            }
            if self.add_indent(self.column) {
                let mark = self.mark();
                self.push(Kind::BlockSequenceStart, mark, mark);
            }
        }
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        self.push_char(Kind::BlockEntry);
        Ok(())
    }

    fn fetch_key(&mut self) -> Result<()> {
        if self.flow_level() == 0 {
            if !self.allow_simple_key {
                return Err(self.error(None, None, "mapping keys are not allowed here"));
            }
            if self.add_indent(self.column) {
                let mark = self.mark();
                self.push(Kind::BlockMappingStart, mark, mark);
            }
        }
        self.allow_simple_key = self.flow_level() == 0;
        self.remove_possible_simple_key()?;
        self.push_char(Kind::Key);
        Ok(())
    }

    fn fetch_value(&mut self) -> Result<()> {
        if let Some(key) = self.take_possible_simple_key() {
            let at = key.token_number - self.tokens_taken;
            self.tokens.insert(
                at,
                Token {
                    kind: Kind::Key,
                    start: key.mark,
                    end: key.mark,
                },
            );
            if self.flow_level() == 0 && self.add_indent(key.column) {
                self.tokens.insert(
                    at,
                    Token {
                        kind: Kind::BlockMappingStart,
                        start: key.mark,
                        end: key.mark,
                    },
                );
            }
            self.allow_simple_key = false;
        } else {
            if self.flow_level() == 0 {
                if !self.allow_simple_key {
                    return Err(self.error(None, None, "mapping values are not allowed here"));
                }
                if self.add_indent(self.column) {
                    let mark = self.mark();
                    self.push(Kind::BlockMappingStart, mark, mark);
                }
            }
            self.allow_simple_key = self.flow_level() == 0;
            self.remove_possible_simple_key()?;
        }
        self.push_char(Kind::Value);
        Ok(())
    }

    fn fetch_anchor(&mut self, alias: bool) -> Result<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_anchor(alias)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_tag(&mut self) -> Result<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_tag()?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_block_scalar(&mut self, style: char) -> Result<()> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        let token = self.scan_block_scalar(style)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_flow_scalar(&mut self, style: char) -> Result<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_flow_scalar(style)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_plain(&mut self) -> Result<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_plain()?;
        self.tokens.push_back(token);
        Ok(())
    }

    // checkers

    fn check_directive(&self) -> bool {
        self.column == 0
    }

    fn check_document_start(&self) -> bool {
        self.column == 0 && self.prefix(3) == "---" && THE_END_SPACE_TAB.contains(self.peek(3))
    }

    fn check_document_end(&self) -> bool {
        self.column == 0 && self.prefix(3) == "..." && THE_END_SPACE_TAB.contains(self.peek(3))
    }

    fn check_block_entry(&self) -> bool {
        THE_END_SPACE_TAB.contains(self.peek(1))
    }

    fn check_key(&self) -> bool {
        self.flow_level() > 0 || THE_END_SPACE_TAB.contains(self.peek(1))
    }

    fn check_value(&self) -> bool {
        if self.v11() {
            if self.flow_level() > 0 {
                return true;
            }
        } else if self.flow_level() > 0 {
            if self.flow_context.last() == Some(&'[') {
                if !THE_END_SPACE_TAB.contains(self.peek(1)) {
                    return false;
                }
            } else if self.tokens.back().is_some_and(|t| t.kind == Kind::Value)
                && !THE_END_SPACE_TAB.contains(self.peek(1))
            {
                return false;
            }
            return true;
        }
        THE_END_SPACE_TAB.contains(self.peek(1))
    }

    fn check_plain(&self) -> bool {
        const INDICATORS: &str = "\0 \t\r\n\u{85}\u{2028}\u{2029}-?:,[]{}#&*!|>'\"%@`";
        let ch = self.ch();
        let ch1 = self.peek(1);
        let flow = self.flow_level() > 0;
        if self.v11() {
            return !INDICATORS.contains(ch)
                || (!THE_END_SPACE_TAB.contains(ch1)
                    && (ch == '-' || (!flow && "?:".contains(ch))));
        }
        if !INDICATORS.contains(ch) {
            return true;
        }
        if ch == '-' && !THE_END_SPACE_TAB.contains(ch1) {
            return true;
        }
        if ch == ':' && flow && !" \t".contains(ch1) {
            return true;
        }
        !THE_END_SPACE_TAB.contains(ch1) && (ch == '-' || (!flow && "?:".contains(ch)))
    }

    // scanners

    fn scan_to_next_token(&mut self) {
        if self.ptr == 0 && self.ch() == '\u{feff}' {
            self.forward(1);
        }
        let white_space = if self.flow_level() > 0 { " \t" } else { " " };
        loop {
            while white_space.contains(self.ch()) {
                self.forward(1);
            }
            if self.ch() == '#' {
                while !THE_END.contains(self.ch()) {
                    self.forward(1);
                }
            }
            if !self.scan_line_break().is_empty() {
                if self.flow_level() == 0 {
                    self.allow_simple_key = true;
                }
            } else {
                break;
            }
        }
    }

    fn scan_directive(&mut self) -> Result<Token> {
        let start_mark = self.mark();
        self.forward(1);
        let name = self.scan_directive_name(start_mark)?;
        let (value, end_mark) = if name == "YAML" {
            let v = self.scan_yaml_directive_value(start_mark)?;
            (v, self.mark())
        } else if name == "TAG" {
            let v = self.scan_tag_directive_value(start_mark)?;
            (v, self.mark())
        } else {
            let end = self.mark();
            while !THE_END.contains(self.ch()) {
                self.forward(1);
            }
            (DirectiveValue::None, end)
        };
        self.scan_directive_ignored_line(start_mark)?;
        Ok(Token {
            kind: Kind::Directive { name, value },
            start: start_mark,
            end: end_mark,
        })
    }

    fn directive_error(&self, start_mark: Mark, problem: &str) -> Error {
        self.error(
            Some("while scanning a directive"),
            Some(start_mark),
            problem,
        )
    }

    fn scan_directive_name(&mut self, start_mark: Mark) -> Result<String> {
        let mut length = 0;
        let mut ch = self.peek(length);
        while ch.is_ascii_alphanumeric() || "-_:.".contains(ch) {
            length += 1;
            ch = self.peek(length);
        }
        let fail = |s: &Self, ch: char| {
            s.directive_error(
                start_mark,
                &format!(
                    "expected alphabetic or numeric character, but found {}",
                    char_repr(ch)
                ),
            )
        };
        if length == 0 {
            return Err(fail(self, ch));
        }
        let value = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if !END_OR_SPACE.contains(ch) {
            return Err(fail(self, ch));
        }
        Ok(value)
    }

    fn scan_yaml_directive_value(&mut self, start_mark: Mark) -> Result<DirectiveValue> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        let (major, major_digits) = self.scan_yaml_directive_number(start_mark)?;
        if self.ch() != '.' {
            return Err(self.directive_error(
                start_mark,
                &format!(
                    "expected a digit or '.', but found {}",
                    char_repr(self.ch())
                ),
            ));
        }
        self.forward(1);
        let (minor, minor_digits) = self.scan_yaml_directive_number(start_mark)?;
        if !END_OR_SPACE.contains(self.ch()) {
            return Err(self.directive_error(
                start_mark,
                &format!(
                    "expected a digit or '.', but found {}",
                    char_repr(self.ch())
                ),
            ));
        }
        self.yaml_version = Some((major, minor));
        self.yaml_version_repr = format!("({major_digits}, {minor_digits})");
        Ok(DirectiveValue::Yaml(
            major,
            minor,
            self.yaml_version_repr.clone(),
        ))
    }

    /// The number (saturated) and its digits as Python's `int()` gives them.
    fn scan_yaml_directive_number(&mut self, start_mark: Mark) -> Result<(u64, String)> {
        let ch = self.ch();
        if !ch.is_ascii_digit() {
            return Err(self.directive_error(
                start_mark,
                &format!("expected a digit, but found {}", char_repr(ch)),
            ));
        }
        let mut length = 0;
        while self.peek(length).is_ascii_digit() {
            length += 1;
        }
        let digits = self.prefix(length);
        let value = digits.chars().fold(0u64, |n, d| {
            n.saturating_mul(10).saturating_add(d as u64 - '0' as u64)
        });
        let digits = match digits.trim_start_matches('0') {
            "" => "0".to_string(),
            d => d.to_string(),
        };
        self.forward(length);
        Ok((value, digits))
    }

    fn scan_tag_directive_value(&mut self, start_mark: Mark) -> Result<DirectiveValue> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        let handle = self.scan_tag_directive_handle(start_mark)?;
        while self.ch() == ' ' {
            self.forward(1);
        }
        let prefix = self.scan_tag_directive_prefix(start_mark)?;
        Ok(DirectiveValue::Tag(handle, prefix))
    }

    fn scan_tag_directive_handle(&mut self, start_mark: Mark) -> Result<String> {
        let value = self.scan_tag_handle("directive", start_mark)?;
        let ch = self.ch();
        if ch != ' ' {
            return Err(self.directive_error(
                start_mark,
                &format!("expected ' ', but found {}", char_repr(ch)),
            ));
        }
        Ok(value)
    }

    fn scan_tag_directive_prefix(&mut self, start_mark: Mark) -> Result<String> {
        let value = self.scan_tag_uri("directive", start_mark)?;
        let ch = self.ch();
        if !END_OR_SPACE.contains(ch) {
            return Err(self.directive_error(
                start_mark,
                &format!("expected ' ', but found {}", char_repr(ch)),
            ));
        }
        Ok(value)
    }

    fn scan_directive_ignored_line(&mut self, start_mark: Mark) -> Result<()> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        if self.ch() == '#' {
            while !THE_END.contains(self.ch()) {
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !THE_END.contains(ch) {
            return Err(self.directive_error(
                start_mark,
                &format!(
                    "expected a comment or a line break, but found {}",
                    char_repr(ch)
                ),
            ));
        }
        self.scan_line_break();
        Ok(())
    }

    fn scan_anchor(&mut self, alias: bool) -> Result<Token> {
        let start_mark = self.mark();
        let name = if alias { "alias" } else { "anchor" };
        self.forward(1);
        let mut length = 0;
        let mut ch = self.peek(length);
        while anchor_char(ch) {
            length += 1;
            ch = self.peek(length);
        }
        let fail = |s: &Self| {
            s.error(
                Some(&format!("while scanning an {name}")),
                Some(start_mark),
                &format!(
                    "expected alphabetic or numeric character, but found {}",
                    char_repr(ch)
                ),
            )
        };
        if length == 0 {
            return Err(fail(self));
        }
        let value = self.prefix(length);
        self.forward(length);
        if !"\0 \t\r\n\u{85}\u{2028}\u{2029}?:,[]{}%@`".contains(ch) {
            return Err(fail(self));
        }
        let end_mark = self.mark();
        let kind = if alias {
            Kind::Alias(value)
        } else {
            Kind::Anchor(value)
        };
        Ok(Token {
            kind,
            start: start_mark,
            end: end_mark,
        })
    }

    fn scan_tag(&mut self) -> Result<Token> {
        let start_mark = self.mark();
        let mut ch = self.peek(1);
        let mut short_handle = "!";
        if ch == '!' {
            short_handle = "!!";
            self.forward(1);
            ch = self.peek(1);
        }
        let (handle, suffix);
        if ch == '<' {
            handle = None;
            self.forward(2);
            suffix = self.scan_tag_uri("tag", start_mark)?;
            if self.ch() != '>' {
                return Err(self.error(
                    Some("while parsing a tag"),
                    Some(start_mark),
                    &format!("expected '>' but found {}", char_repr(self.ch())),
                ));
            }
            self.forward(1);
        } else if THE_END_SPACE_TAB.contains(ch) {
            handle = None;
            suffix = short_handle.to_string();
            self.forward(1);
        } else {
            let mut length = 1;
            let mut use_handle = false;
            while !END_OR_SPACE.contains(ch) {
                if ch == '!' {
                    use_handle = true;
                    break;
                }
                length += 1;
                ch = self.peek(length);
            }
            if use_handle {
                handle = Some(self.scan_tag_handle("tag", start_mark)?);
            } else {
                handle = Some(short_handle.to_string());
                self.forward(1);
            }
            suffix = self.scan_tag_uri("tag", start_mark)?;
        }
        let ch = self.ch();
        if !END_OR_SPACE.contains(ch) {
            return Err(self.error(
                Some("while scanning a tag"),
                Some(start_mark),
                &format!("expected ' ', but found {}", char_repr(ch)),
            ));
        }
        let end_mark = self.mark();
        Ok(Token {
            kind: Kind::Tag { handle, suffix },
            start: start_mark,
            end: end_mark,
        })
    }

    fn scan_block_scalar(&mut self, style: char) -> Result<Token> {
        let folded = style == '>';
        let mut chunks = String::new();
        let start_mark = self.mark();
        self.forward(1);
        let (chomping, increment) = self.scan_block_scalar_indicators(start_mark)?;
        self.scan_block_scalar_ignored_line(start_mark)?;

        let mut min_indent = self.indent + 1;
        let indent;
        let (mut breaks, mut end_mark);
        match increment {
            None => {
                // (the top_level_block_style_scalar_no_indent_error_1_1 option is off)
                let (b, max_indent, e) = self.scan_block_scalar_indentation()?;
                breaks = b;
                end_mark = e;
                indent = min_indent.max(max_indent as isize);
            }
            Some(increment) => {
                if min_indent < 1 {
                    min_indent = 1;
                }
                indent = min_indent + increment as isize - 1;
                (breaks, end_mark) = self.scan_block_scalar_breaks(indent);
            }
        }
        let mut line_break = String::new();

        while self.column as isize == indent && self.ch() != '\0' {
            for b in &breaks {
                chunks.push_str(b);
            }
            let leading_non_space = !" \t".contains(self.ch());
            let mut length = 0;
            while !THE_END.contains(self.peek(length)) {
                length += 1;
            }
            chunks.push_str(&self.prefix(length));
            self.forward(length);
            line_break = self.scan_line_break();
            (breaks, end_mark) = self.scan_block_scalar_breaks(indent);
            if min_indent == 0 && (self.check_document_start() || self.check_document_end()) {
                break;
            }
            if self.column as isize == indent && self.ch() != '\0' {
                if folded && line_break == "\n" && leading_non_space && !" \t".contains(self.ch()) {
                    if breaks.is_empty() {
                        chunks.push(' ');
                    }
                } else {
                    chunks.push_str(&line_break);
                }
            } else {
                break;
            }
        }

        if chomping != Some(false) {
            chunks.push_str(&line_break);
        }
        if chomping == Some(true) {
            for b in &breaks {
                chunks.push_str(b);
            }
        }
        if chomping != Some(true) && !breaks.is_empty() {
            // the trailing breaks, and the whitespace and comments after them
            self.scan_to_next_token();
        }
        Ok(Token {
            kind: Kind::Scalar {
                value: chunks,
                plain: false,
                style: Some(style),
            },
            start: start_mark,
            end: end_mark,
        })
    }

    fn block_scalar_error(&self, start_mark: Mark, problem: &str) -> Error {
        self.error(
            Some("while scanning a block scalar"),
            Some(start_mark),
            problem,
        )
    }

    fn scan_block_scalar_indicators(
        &mut self,
        start_mark: Mark,
    ) -> Result<(Option<bool>, Option<u32>)> {
        let mut chomping = None;
        let mut increment = None;
        let zero = "expected indentation indicator in the range 1-9, but found 0";
        let mut ch = self.ch();
        if ch == '+' || ch == '-' {
            chomping = Some(ch == '+');
            self.forward(1);
            ch = self.ch();
            if let Some(d) = ch.to_digit(10).filter(|_| ch.is_ascii_digit()) {
                if d == 0 {
                    return Err(self.block_scalar_error(start_mark, zero));
                }
                increment = Some(d);
                self.forward(1);
            }
        } else if let Some(d) = ch.to_digit(10).filter(|_| ch.is_ascii_digit()) {
            if d == 0 {
                return Err(self.block_scalar_error(start_mark, zero));
            }
            increment = Some(d);
            self.forward(1);
            ch = self.ch();
            if ch == '+' || ch == '-' {
                chomping = Some(ch == '+');
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !END_OR_SPACE.contains(ch) {
            return Err(self.block_scalar_error(
                start_mark,
                &format!(
                    "expected chomping or indentation indicators, but found {}",
                    char_repr(ch)
                ),
            ));
        }
        Ok((chomping, increment))
    }

    fn scan_block_scalar_ignored_line(&mut self, start_mark: Mark) -> Result<()> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        if self.ch() == '#' {
            while !THE_END.contains(self.ch()) {
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !THE_END.contains(ch) {
            return Err(self.block_scalar_error(
                start_mark,
                &format!(
                    "expected a comment or a line break, but found {}",
                    char_repr(ch)
                ),
            ));
        }
        self.scan_line_break();
        Ok(())
    }

    fn scan_block_scalar_indentation(&mut self) -> Result<(Vec<String>, usize, Mark)> {
        let mut chunks = Vec::new();
        let mut first_indent: isize = -1;
        let mut max_indent = 0;
        let mut end_mark = self.mark();
        while " \r\n\u{85}\u{2028}\u{2029}".contains(self.ch()) {
            if self.ch() != ' ' {
                if first_indent < 0 {
                    first_indent = self.column as isize;
                }
                chunks.push(self.scan_line_break());
                end_mark = self.mark();
            } else {
                self.forward(1);
                if self.column > max_indent {
                    max_indent = self.column;
                }
            }
        }
        if first_indent > 0 && max_indent as isize > first_indent {
            return Err(Marked {
                context: Some("more indented follow up line than first in a block scalar"),
                context_mark: Some(self.mark()),
                problem: None,
                problem_mark: None,
                note: None,
            }
            .error("ScannerError", self.buf));
        }
        Ok((chunks, max_indent, end_mark))
    }

    fn scan_block_scalar_breaks(&mut self, indent: isize) -> (Vec<String>, Mark) {
        let mut chunks = Vec::new();
        let mut end_mark = self.mark();
        while (self.column as isize) < indent && self.ch() == ' ' {
            self.forward(1);
        }
        while BREAKS.contains(self.ch()) {
            chunks.push(self.scan_line_break());
            end_mark = self.mark();
            while (self.column as isize) < indent && self.ch() == ' ' {
                self.forward(1);
            }
        }
        (chunks, end_mark)
    }

    fn scan_flow_scalar(&mut self, style: char) -> Result<Token> {
        let double = style == '"';
        let mut chunks = String::new();
        let start_mark = self.mark();
        let quote = self.ch();
        self.forward(1);
        self.scan_flow_scalar_non_spaces(double, start_mark, &mut chunks)?;
        while self.ch() != quote {
            self.scan_flow_scalar_spaces(double, start_mark, &mut chunks)?;
            self.scan_flow_scalar_non_spaces(double, start_mark, &mut chunks)?;
        }
        self.forward(1);
        let end_mark = self.mark();
        Ok(Token {
            kind: Kind::Scalar {
                value: chunks,
                plain: false,
                style: Some(style),
            },
            start: start_mark,
            end: end_mark,
        })
    }

    fn scan_flow_scalar_non_spaces(
        &mut self,
        double: bool,
        start_mark: Mark,
        chunks: &mut String,
    ) -> Result<()> {
        loop {
            let mut length = 0;
            while !" \n'\"\\\0\t\r\u{85}\u{2028}\u{2029}".contains(self.peek(length)) {
                length += 1;
            }
            if length != 0 {
                chunks.push_str(&self.prefix(length));
                self.forward(length);
            }
            let ch = self.ch();
            if !double && ch == '\'' && self.peek(1) == '\'' {
                chunks.push('\'');
                self.forward(2);
            } else if (double && ch == '\'') || (!double && (ch == '"' || ch == '\\')) {
                chunks.push(ch);
                self.forward(1);
            } else if double && ch == '\\' {
                self.forward(1);
                let ch = self.ch();
                if let Some(r) = escape_replacement(ch) {
                    chunks.push(r);
                    self.forward(1);
                } else if let Some(length) = match ch {
                    'x' => Some(2),
                    'u' => Some(4),
                    'U' => Some(8),
                    _ => None,
                } {
                    self.forward(1);
                    for k in 0..length {
                        if !self.peek(k).is_ascii_hexdigit() {
                            return Err(self.error(
                                Some("while scanning a double-quoted scalar"),
                                Some(start_mark),
                                &format!(
                                    "expected escape sequence of {length} hexdecimal numbers, but found {}",
                                    char_repr(self.peek(k))
                                ),
                            ));
                        }
                    }
                    let code = u32::from_str_radix(&self.prefix(length), 16).unwrap_or(u32::MAX);
                    self.forward(length);
                    if code > 0x10ffff {
                        return Err(Error::new("ValueError", "chr() arg not in range(0x110000)"));
                    }
                    match char::from_u32(code) {
                        Some(c) => chunks.push(c),
                        None => {
                            // A surrogate, which Python keeps as is. Rust strings can't
                            // hold one, so a pair (as in JSON from Python's json.dumps)
                            // becomes the character it encodes.
                            let low = (self.peek(0) == '\\' && self.peek(1) == 'u')
                                .then(|| self.buf.get(self.ptr + 2..self.ptr + 6))
                                .flatten()
                                .filter(|h| h.iter().all(char::is_ascii_hexdigit))
                                .and_then(|h| {
                                    u32::from_str_radix(&h.iter().collect::<String>(), 16).ok()
                                })
                                .filter(|l| (0xdc00..0xe000).contains(l) && code < 0xdc00);
                            let Some(low) = low else {
                                return Err(Error::new(
                                    "ValueError",
                                    format!("lone surrogate \\u{code:04x} isn't supported"),
                                ));
                            };
                            let c = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                            chunks.push(char::from_u32(c).unwrap_or('\u{fffd}'));
                            self.forward(6);
                        }
                    }
                } else if BREAKS.contains(ch) {
                    self.scan_line_break();
                    self.scan_flow_scalar_breaks(start_mark, chunks)?;
                } else {
                    return Err(self.error(
                        Some("while scanning a double-quoted scalar"),
                        Some(start_mark),
                        &format!("found unknown escape character {}", char_repr(ch)),
                    ));
                }
            } else {
                return Ok(());
            }
        }
    }

    fn scan_flow_scalar_spaces(
        &mut self,
        _double: bool,
        start_mark: Mark,
        chunks: &mut String,
    ) -> Result<()> {
        let mut length = 0;
        while " \t".contains(self.peek(length)) {
            length += 1;
        }
        let whitespaces = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if ch == '\0' {
            return Err(self.error(
                Some("while scanning a quoted scalar"),
                Some(start_mark),
                "found unexpected end of stream",
            ));
        } else if BREAKS.contains(ch) {
            let line_break = self.scan_line_break();
            let mut breaks = String::new();
            self.scan_flow_scalar_breaks(start_mark, &mut breaks)?;
            if line_break != "\n" {
                chunks.push_str(&line_break);
            } else if breaks.is_empty() {
                chunks.push(' ');
            }
            chunks.push_str(&breaks);
        } else {
            chunks.push_str(&whitespaces);
        }
        Ok(())
    }

    fn scan_flow_scalar_breaks(&mut self, start_mark: Mark, chunks: &mut String) -> Result<()> {
        loop {
            let prefix = self.prefix(3);
            if (prefix == "---" || prefix == "...") && THE_END_SPACE_TAB.contains(self.peek(3)) {
                return Err(self.error(
                    Some("while scanning a quoted scalar"),
                    Some(start_mark),
                    "found unexpected document separator",
                ));
            }
            while " \t".contains(self.ch()) {
                self.forward(1);
            }
            if BREAKS.contains(self.ch()) {
                chunks.push_str(&self.scan_line_break());
            } else {
                return Ok(());
            }
        }
    }

    fn scan_plain(&mut self) -> Result<Token> {
        let mut chunks = String::new();
        let start_mark = self.mark();
        let mut end_mark = start_mark;
        let indent = self.indent + 1;
        let mut spaces: Option<String> = Some(String::new());
        let flow = self.flow_level() > 0;
        loop {
            let mut length = 0;
            if self.ch() == '#' {
                break;
            }
            let mut ch;
            loop {
                ch = self.peek(length);
                let part_of_scalar = (ch == ':'
                    && !THE_END_SPACE_TAB.contains(self.peek(length + 1)))
                    || (ch == '?' && !self.v11());
                let end = THE_END_SPACE_TAB.contains(ch)
                    || (!flow && ch == ':' && THE_END_SPACE_TAB.contains(self.peek(length + 1)))
                    || (flow && ",:?[]{}".contains(ch));
                if end && !part_of_scalar {
                    break;
                }
                length += 1;
            }
            if flow
                && ch == ':'
                && !"\0 \t\r\n\u{85}\u{2028}\u{2029},[]{}".contains(self.peek(length + 1))
            {
                self.forward(length);
                return Err(Marked {
                    context: Some("while scanning a plain scalar"),
                    context_mark: Some(start_mark),
                    problem: Some("found unexpected ':'"),
                    problem_mark: Some(self.mark()),
                    note: Some(
                        "Please check http://pyyaml.org/wiki/YAMLColonInFlowContext for details.",
                    ),
                }
                .error("ScannerError", self.buf));
            }
            if length == 0 {
                break;
            }
            self.allow_simple_key = false;
            if let Some(s) = &spaces {
                chunks.push_str(s);
            }
            chunks.push_str(&self.prefix(length));
            self.forward(length);
            end_mark = self.mark();
            spaces = self.scan_plain_spaces();
            let stop = match &spaces {
                None => true,
                Some(s) => s.is_empty(),
            };
            if stop || self.ch() == '#' || (!flow && (self.column as isize) < indent) {
                break;
            }
        }
        Ok(Token {
            kind: Kind::Scalar {
                value: chunks,
                plain: true,
                style: None,
            },
            start: start_mark,
            end: end_mark,
        })
    }

    /// The whitespace after a word of a plain scalar, folded, or `None` at a
    /// document separator.
    fn scan_plain_spaces(&mut self) -> Option<String> {
        let mut chunks = String::new();
        let mut length = 0;
        while self.peek(length) == ' ' {
            length += 1;
        }
        let whitespaces = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if BREAKS.contains(ch) {
            let line_break = self.scan_line_break();
            self.allow_simple_key = true;
            let separator = |s: &Self| {
                let prefix = s.prefix(3);
                (prefix == "---" || prefix == "...") && THE_END_SPACE_TAB.contains(s.peek(3))
            };
            if separator(self) {
                return None;
            }
            let mut breaks = String::new();
            while " \r\n\u{85}\u{2028}\u{2029}".contains(self.ch()) {
                if self.ch() == ' ' {
                    self.forward(1);
                } else {
                    breaks.push_str(&self.scan_line_break());
                    if separator(self) {
                        return None;
                    }
                }
            }
            if line_break != "\n" {
                chunks.push_str(&line_break);
            } else if breaks.is_empty() {
                chunks.push(' ');
            }
            chunks.push_str(&breaks);
        } else if !whitespaces.is_empty() {
            chunks.push_str(&whitespaces);
        }
        Some(chunks)
    }

    fn scan_tag_handle(&mut self, name: &str, start_mark: Mark) -> Result<String> {
        let ch = self.ch();
        if ch != '!' {
            return Err(self.error(
                Some(&format!("while scanning an {name}")),
                Some(start_mark),
                &format!("expected '!', but found {}", char_repr(ch)),
            ));
        }
        let mut length = 1;
        let mut ch = self.peek(length);
        if ch != ' ' {
            while ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                length += 1;
                ch = self.peek(length);
            }
            if ch != '!' {
                self.forward(length);
                return Err(self.error(
                    Some(&format!("while scanning an {name}")),
                    Some(start_mark),
                    &format!("expected '!' but found {}", char_repr(ch)),
                ));
            }
            length += 1;
        }
        let value = self.prefix(length);
        self.forward(length);
        Ok(value)
    }

    fn scan_tag_uri(&mut self, name: &str, start_mark: Mark) -> Result<String> {
        let mut chunks = String::new();
        let mut any = false;
        let mut length = 0;
        let mut ch = self.peek(length);
        let hash_ok = self.processing_version() > (1, 1);
        while ch.is_ascii_alphanumeric()
            || "-;/?:@&=+$,_.!~*'()[]%".contains(ch)
            || (hash_ok && ch == '#')
        {
            if ch == '%' {
                chunks.push_str(&self.prefix(length));
                self.forward(length);
                length = 0;
                chunks.push_str(&self.scan_uri_escapes(name, start_mark)?);
                any = true;
            } else {
                length += 1;
            }
            ch = self.peek(length);
        }
        if length != 0 {
            chunks.push_str(&self.prefix(length));
            self.forward(length);
            any = true;
        }
        if !any {
            return Err(self.error(
                Some(&format!("while parsing an {name}")),
                Some(start_mark),
                &format!("expected URI, but found {}", char_repr(ch)),
            ));
        }
        Ok(chunks)
    }

    fn scan_uri_escapes(&mut self, name: &str, start_mark: Mark) -> Result<String> {
        let mut code_bytes = Vec::new();
        let mark = self.mark();
        while self.ch() == '%' {
            self.forward(1);
            for k in 0..2 {
                if !self.peek(k).is_ascii_hexdigit() {
                    return Err(self.error(
                        Some(&format!("while scanning an {name}")),
                        Some(start_mark),
                        &format!(
                            "expected URI escape sequence of 2 hexdecimal numbers, but found {}",
                            char_repr(self.peek(k))
                        ),
                    ));
                }
            }
            code_bytes.push(u8::from_str_radix(&self.prefix(2), 16).unwrap_or(0));
            self.forward(2);
        }
        match crate::py::decode_text(&code_bytes) {
            Ok(_) => Ok(String::from_utf8(code_bytes).unwrap_or_default()),
            Err(e) => Err(scanner_error(
                self.buf,
                Some(&format!("while scanning an {name}")),
                Some(start_mark),
                &e,
                mark,
            )),
        }
    }

    fn scan_line_break(&mut self) -> String {
        let ch = self.ch();
        if "\r\n\u{85}".contains(ch) {
            if self.prefix(2) == "\r\n" {
                self.forward(2);
            } else {
                self.forward(1);
            }
            return "\n".into();
        } else if ch == '\u{2028}' || ch == '\u{2029}' {
            self.forward(1);
            return ch.to_string();
        }
        String::new()
    }
}

/// `check_anchorname_char`.
fn anchor_char(ch: char) -> bool {
    if ",[]{}".contains(ch) {
        return false;
    }
    matches!(ch, '\x21'..='\x7e' | '\u{a0}'..='\u{d7ff}' | '\u{10000}'..='\u{10ffff}')
        || (('\u{e000}'..='\u{fffd}').contains(&ch) && ch != '\u{feff}')
}

/// The character a one-character escape in a double-quoted scalar stands for.
fn escape_replacement(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '\0',
        'a' => '\x07',
        'b' => '\x08',
        't' | '\t' => '\t',
        'n' => '\n',
        'v' => '\x0b',
        'f' => '\x0c',
        'r' => '\r',
        'e' => '\x1b',
        ' ' => ' ',
        '"' => '"',
        '/' => '/',
        '\\' => '\\',
        'N' => '\u{85}',
        '_' => '\u{a0}',
        'L' => '\u{2028}',
        'P' => '\u{2029}',
        _ => return None,
    })
}
