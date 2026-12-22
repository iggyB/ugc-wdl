//! ruamel.yaml's `Parser`: tokens to events.

use std::collections::HashMap;

use super::scanner::{DirectiveValue, Kind, Scanner, Token};
use super::{Error, Mark, Marked};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EventKind {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias(String),
    Scalar {
        anchor: Option<String>,
        tag: Option<String>,
        /// Whether the tag may be resolved from the value, as a plain scalar or
        /// one that isn't.
        implicit: (bool, bool),
        value: String,
    },
    SequenceStart {
        anchor: Option<String>,
        tag: Option<String>,
    },
    SequenceEnd,
    MappingStart {
        anchor: Option<String>,
        tag: Option<String>,
    },
    MappingEnd,
}

#[derive(Debug, Clone)]
pub(crate) struct Event {
    pub kind: EventKind,
    pub start: Mark,
}

#[derive(Debug, Clone, Copy)]
enum State {
    ImplicitDocumentStart,
    DocumentStart,
    DocumentEnd,
    DocumentContent,
    BlockNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    IndentlessSequenceEntry,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingValue,
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingValue,
    FlowMappingEmptyValue,
}

type Result<T> = std::result::Result<T, Error>;

pub(crate) struct Parser<'a> {
    pub scanner: Scanner<'a>,
    current: Option<Event>,
    /// `None` once the stream has ended.
    state: Option<State>,
    started: bool,
    states: Vec<State>,
    marks: Vec<Mark>,
    tag_handles: HashMap<String, String>,
}

fn default_tags() -> HashMap<String, String> {
    HashMap::from([
        ("!".to_string(), "!".to_string()),
        ("!!".to_string(), "tag:yaml.org,2002:".to_string()),
    ])
}

impl<'a> Parser<'a> {
    pub fn new(buf: &'a [char]) -> Parser<'a> {
        Parser {
            scanner: Scanner::new(buf),
            current: None,
            state: None,
            started: false,
            states: Vec::new(),
            marks: Vec::new(),
            tag_handles: HashMap::new(),
        }
    }

    pub fn processing_version(&self) -> (u64, u64) {
        self.scanner.processing_version()
    }

    /// The `repr()` of the version of the last `%YAML` directive scanned.
    pub fn version_repr(&self) -> &str {
        &self.scanner.yaml_version_repr
    }

    fn error(
        &self,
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
        .error("ParserError", self.scanner.buf)
    }

    pub fn peek_event(&mut self) -> Result<Option<&Event>> {
        if self.current.is_none() {
            self.current = self.next()?;
        }
        Ok(self.current.as_ref())
    }

    pub fn get_event(&mut self) -> Result<Option<Event>> {
        if self.current.is_none() {
            self.current = self.next()?;
        }
        Ok(self.current.take())
    }

    /// Whether the next event is one the predicate accepts.
    pub fn check(&mut self, f: impl Fn(&EventKind) -> bool) -> Result<bool> {
        Ok(self.peek_event()?.is_some_and(|e| f(&e.kind)))
    }

    fn next(&mut self) -> Result<Option<Event>> {
        if !self.started {
            self.started = true;
            let token = self.get_token()?;
            self.state = Some(State::ImplicitDocumentStart);
            return Ok(Some(Event {
                kind: EventKind::StreamStart,
                start: token.start,
            }));
        }
        let Some(state) = self.state else {
            return Ok(None);
        };
        Ok(Some(match state {
            State::ImplicitDocumentStart => self.parse_implicit_document_start()?,
            State::DocumentStart => self.parse_document_start()?,
            State::DocumentEnd => self.parse_document_end()?,
            State::DocumentContent => self.parse_document_content()?,
            State::BlockNode => self.parse_node(true, false)?,
            State::BlockSequenceFirstEntry => {
                let token = self.get_token()?;
                self.marks.push(token.start);
                self.parse_block_sequence_entry()?
            }
            State::BlockSequenceEntry => self.parse_block_sequence_entry()?,
            State::IndentlessSequenceEntry => self.parse_indentless_sequence_entry()?,
            State::BlockMappingFirstKey => {
                let token = self.get_token()?;
                self.marks.push(token.start);
                self.parse_block_mapping_key()?
            }
            State::BlockMappingKey => self.parse_block_mapping_key()?,
            State::BlockMappingValue => self.parse_block_mapping_value()?,
            State::FlowSequenceFirstEntry => {
                let token = self.get_token()?;
                self.marks.push(token.start);
                self.parse_flow_sequence_entry(true)?
            }
            State::FlowSequenceEntry => self.parse_flow_sequence_entry(false)?,
            State::FlowSequenceEntryMappingKey => self.parse_flow_sequence_entry_mapping_key()?,
            State::FlowSequenceEntryMappingValue => {
                self.parse_flow_sequence_entry_mapping_value()?
            }
            State::FlowSequenceEntryMappingEnd => {
                self.state = Some(State::FlowSequenceEntry);
                let token = self.peek_token()?;
                Event {
                    kind: EventKind::MappingEnd,
                    start: token.start,
                }
            }
            State::FlowMappingFirstKey => {
                let token = self.get_token()?;
                self.marks.push(token.start);
                self.parse_flow_mapping_key(true)?
            }
            State::FlowMappingKey => self.parse_flow_mapping_key(false)?,
            State::FlowMappingValue => self.parse_flow_mapping_value()?,
            State::FlowMappingEmptyValue => {
                self.state = Some(State::FlowMappingKey);
                let mark = self.peek_token()?.start;
                empty_scalar(mark)
            }
        }))
    }

    // the scanner

    fn peek_token(&mut self) -> Result<Token> {
        Ok(self
            .scanner
            .peek_token()?
            .cloned()
            .expect("tokens until the stream ends"))
    }

    fn get_token(&mut self) -> Result<Token> {
        Ok(self
            .scanner
            .get_token()?
            .expect("tokens until the stream ends"))
    }

    fn check_token(&mut self, f: impl Fn(&Kind) -> bool) -> Result<bool> {
        self.scanner.check(f)
    }

    fn pop_state(&mut self) {
        self.state = self.states.pop();
    }

    // the grammar

    fn parse_implicit_document_start(&mut self) -> Result<Event> {
        if !self.check_token(|k| {
            matches!(
                k,
                Kind::Directive { .. } | Kind::DocumentStart | Kind::StreamEnd
            )
        })? {
            self.tag_handles = default_tags();
            let token = self.peek_token()?;
            self.states.push(State::DocumentEnd);
            self.state = Some(State::BlockNode);
            Ok(Event {
                kind: EventKind::DocumentStart,
                start: token.start,
            })
        } else {
            self.parse_document_start()
        }
    }

    fn parse_document_start(&mut self) -> Result<Event> {
        while self.check_token(|k| *k == Kind::DocumentEnd)? {
            self.get_token()?;
        }
        if !self.check_token(|k| *k == Kind::StreamEnd)? {
            self.process_directives()?;
            if !self.check_token(|k| *k == Kind::DocumentStart)? {
                let token = self.peek_token()?;
                return Err(Marked::problem(
                    &format!(
                        "expected '<document start>', but found ({},)",
                        crate::py::repr(token.id())
                    ),
                    token.start,
                )
                .error("ParserError", self.scanner.buf));
            }
            let token = self.get_token()?;
            self.states.push(State::DocumentEnd);
            self.state = Some(State::DocumentContent);
            Ok(Event {
                kind: EventKind::DocumentStart,
                start: token.start,
            })
        } else {
            let token = self.get_token()?;
            self.state = None;
            Ok(Event {
                kind: EventKind::StreamEnd,
                start: token.start,
            })
        }
    }

    fn parse_document_end(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        let start = token.start;
        let mut explicit = false;
        if token.kind == Kind::DocumentEnd {
            let token = self.get_token()?;
            let pt = self.peek_token()?;
            if pt.kind != Kind::StreamEnd && token.end.line == pt.start.line {
                return Err(Marked::problem(
                    &format!(
                        "found non-comment content after document end marker, ({},)",
                        crate::py::repr(pt.id())
                    ),
                    pt.start,
                )
                .error("ParserError", self.scanner.buf));
            }
            explicit = true;
        }
        self.state = Some(if self.processing_version() == (1, 1) || !explicit {
            State::DocumentStart
        } else {
            State::ImplicitDocumentStart
        });
        Ok(Event {
            kind: EventKind::DocumentEnd,
            start,
        })
    }

    fn parse_document_content(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        if matches!(
            token.kind,
            Kind::Directive { .. } | Kind::DocumentStart | Kind::DocumentEnd | Kind::StreamEnd
        ) {
            self.pop_state();
            Ok(empty_scalar(token.start))
        } else {
            self.parse_node(true, false)
        }
    }

    fn process_directives(&mut self) -> Result<()> {
        let mut yaml_version = None;
        self.tag_handles = HashMap::new();
        while self.check_token(|k| matches!(k, Kind::Directive { .. }))? {
            let token = self.get_token()?;
            let Kind::Directive { name, value } = &token.kind else {
                unreachable!()
            };
            match (name.as_str(), value) {
                ("YAML", DirectiveValue::Yaml(major, minor, text)) => {
                    if yaml_version.is_some() {
                        return Err(
                            Marked::problem("found duplicate YAML directive", token.start)
                                .error("ParserError", self.scanner.buf),
                        );
                    }
                    if *major != 1 {
                        return Err(Marked::problem(
                            "found incompatible YAML document (version 1.* is required)",
                            token.start,
                        )
                        .error("ParserError", self.scanner.buf));
                    }
                    yaml_version = Some((*minor, text.clone()));
                }
                ("TAG", DirectiveValue::Tag(handle, prefix)) => {
                    if self.tag_handles.contains_key(handle) {
                        return Err(Marked::problem(
                            &format!("duplicate tag handle {}", crate::py::repr(handle)),
                            token.start,
                        )
                        .error("ParserError", self.scanner.buf));
                    }
                    self.tag_handles.insert(handle.clone(), prefix.clone());
                }
                _ => {}
            }
        }
        if let Some((minor, text)) = yaml_version
            && minor != 1
            && minor != 2
        {
            return Err(Error::new(
                "AssertionError",
                format!("version minor part can only be 2 or 1, got {text}"),
            ));
        }
        for (k, v) in default_tags() {
            self.tag_handles.entry(k).or_insert(v);
        }
        Ok(())
    }

    /// The tag a tag token stands for (ruamel.yaml's `str(Tag(...))`).
    fn tag(&self, handle: &Option<String>, suffix: &str) -> Result<String> {
        let decoded = uri_decoded(suffix)?;
        Ok(match handle {
            None => decoded,
            Some(h) => format!("{}{decoded}", self.tag_handles[h]),
        })
    }

    fn parse_node(&mut self, block: bool, indentless_sequence: bool) -> Result<Event> {
        let token = self.peek_token()?;
        if let Kind::Alias(name) = token.kind {
            self.get_token()?;
            self.pop_state();
            return Ok(Event {
                kind: EventKind::Alias(name),
                start: token.start,
            });
        }
        let mut anchor = None;
        let mut tag_token: Option<(Option<String>, String)> = None;
        let mut start_mark = None;
        let mut end_mark = None;
        let mut tag_mark = None;
        if let Kind::Anchor(name) = token.kind {
            self.get_token()?;
            start_mark = Some(token.start);
            end_mark = Some(token.end);
            anchor = Some(name);
            let next = self.peek_token()?;
            if let Kind::Tag { handle, suffix } = next.kind {
                self.get_token()?;
                tag_mark = Some(next.start);
                end_mark = Some(next.end);
                tag_token = Some((handle, suffix));
            }
        } else if let Kind::Tag { handle, suffix } = token.kind {
            self.get_token()?;
            start_mark = Some(token.start);
            tag_mark = Some(token.start);
            end_mark = Some(token.end);
            tag_token = Some((handle, suffix));
            let next = self.peek_token()?;
            if let Kind::Anchor(name) = next.kind {
                self.get_token()?;
                start_mark = Some(next.start);
                tag_mark = Some(next.start);
                end_mark = Some(next.end);
                anchor = Some(name);
            }
        }
        let mut tag = None;
        if let Some((handle, suffix)) = &tag_token {
            if let Some(h) = handle
                .as_ref()
                .filter(|h| !self.tag_handles.contains_key(*h))
            {
                return Err(self.error(
                    Some("while parsing a node"),
                    start_mark,
                    &format!("found undefined tag handle {}", crate::py::repr(h)),
                    tag_mark.unwrap_or(token.start),
                ));
            }
            tag = Some(self.tag(handle, suffix)?);
        }
        let (start_mark, end_mark) = match start_mark {
            Some(s) => (s, end_mark.unwrap_or(s)),
            None => {
                let s = self.peek_token()?.start;
                (s, s)
            }
        };
        let _ = end_mark;
        let nonspecific = tag.as_deref() == Some("!");
        let implicit = tag.is_none() || nonspecific;
        let token = self.peek_token()?;
        if indentless_sequence && token.kind == Kind::BlockEntry {
            self.state = Some(State::IndentlessSequenceEntry);
            return Ok(Event {
                kind: EventKind::SequenceStart { anchor, tag },
                start: start_mark,
            });
        }
        let _ = implicit;
        let kind = match token.kind {
            Kind::Scalar { value, plain, .. } => {
                self.get_token()?;
                let implicit = if (plain && tag.is_none()) || nonspecific {
                    (true, false)
                } else if tag.is_none() {
                    (false, true)
                } else {
                    (false, false)
                };
                self.pop_state();
                EventKind::Scalar {
                    anchor,
                    tag,
                    implicit,
                    value,
                }
            }
            Kind::FlowSequenceStart => {
                self.state = Some(State::FlowSequenceFirstEntry);
                EventKind::SequenceStart { anchor, tag }
            }
            Kind::FlowMappingStart => {
                self.state = Some(State::FlowMappingFirstKey);
                EventKind::MappingStart { anchor, tag }
            }
            Kind::BlockSequenceStart if block => {
                self.state = Some(State::BlockSequenceFirstEntry);
                EventKind::SequenceStart { anchor, tag }
            }
            Kind::BlockMappingStart if block => {
                self.state = Some(State::BlockMappingFirstKey);
                EventKind::MappingStart { anchor, tag }
            }
            _ if anchor.is_some() || tag.is_some() => {
                self.pop_state();
                EventKind::Scalar {
                    anchor,
                    tag,
                    implicit: (implicit, false),
                    value: String::new(),
                }
            }
            _ => {
                let node = if block { "block" } else { "flow" };
                return Err(self.error(
                    Some(&format!("while parsing a {node} node")),
                    Some(start_mark),
                    &format!(
                        "expected the node content, but found {}",
                        crate::py::repr(token.id())
                    ),
                    token.start,
                ));
            }
        };
        Ok(Event {
            kind,
            start: start_mark,
        })
    }

    fn parse_block_sequence_entry(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        if token.kind == Kind::BlockEntry {
            let token = self.get_token()?;
            if !self.check_token(|k| matches!(k, Kind::BlockEntry | Kind::BlockEnd))? {
                self.states.push(State::BlockSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = Some(State::BlockSequenceEntry);
            return Ok(empty_scalar(token.end));
        }
        if token.kind != Kind::BlockEnd {
            return Err(self.error(
                Some("while parsing a block collection"),
                self.marks.last().copied(),
                &format!(
                    "expected <block end>, but found {}",
                    crate::py::repr(token.id())
                ),
                token.start,
            ));
        }
        let token = self.get_token()?;
        self.pop_state();
        self.marks.pop();
        Ok(Event {
            kind: EventKind::SequenceEnd,
            start: token.start,
        })
    }

    fn parse_indentless_sequence_entry(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        if token.kind == Kind::BlockEntry {
            let token = self.get_token()?;
            if !self.check_token(|k| {
                matches!(
                    k,
                    Kind::BlockEntry | Kind::Key | Kind::Value | Kind::BlockEnd
                )
            })? {
                self.states.push(State::IndentlessSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = Some(State::IndentlessSequenceEntry);
            return Ok(empty_scalar(token.end));
        }
        self.pop_state();
        Ok(Event {
            kind: EventKind::SequenceEnd,
            start: token.start,
        })
    }

    fn parse_block_mapping_key(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        if token.kind == Kind::Key {
            let token = self.get_token()?;
            if !self.check_token(|k| matches!(k, Kind::Key | Kind::Value | Kind::BlockEnd))? {
                self.states.push(State::BlockMappingValue);
                return self.parse_node(true, true);
            }
            self.state = Some(State::BlockMappingValue);
            return Ok(empty_scalar(token.end));
        }
        if self.processing_version() > (1, 1) && token.kind == Kind::Value {
            self.state = Some(State::BlockMappingValue);
            return Ok(empty_scalar(token.start));
        }
        if token.kind != Kind::BlockEnd {
            return Err(self.error(
                Some("while parsing a block mapping"),
                self.marks.last().copied(),
                &format!(
                    "expected <block end>, but found {}",
                    crate::py::repr(token.id())
                ),
                token.start,
            ));
        }
        let token = self.get_token()?;
        self.pop_state();
        self.marks.pop();
        Ok(Event {
            kind: EventKind::MappingEnd,
            start: token.start,
        })
    }

    fn parse_block_mapping_value(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        if token.kind == Kind::Value {
            self.get_token()?;
            if !self.check_token(|k| matches!(k, Kind::Key | Kind::Value | Kind::BlockEnd))? {
                self.states.push(State::BlockMappingKey);
                return self.parse_node(true, true);
            }
            self.state = Some(State::BlockMappingKey);
            // at the end of the next token, not the value's (looking for a
            // comment, ruamel.yaml replaces the token it marks the scalar with)
            let next = self.peek_token()?;
            return Ok(empty_scalar(next.end));
        }
        self.state = Some(State::BlockMappingKey);
        Ok(empty_scalar(token.start))
    }

    fn parse_flow_sequence_entry(&mut self, first: bool) -> Result<Event> {
        if !self.check_token(|k| *k == Kind::FlowSequenceEnd)? {
            if !first {
                let token = self.peek_token()?;
                if token.kind == Kind::FlowEntry {
                    self.get_token()?;
                } else {
                    return Err(self.error(
                        Some("while parsing a flow sequence"),
                        self.marks.last().copied(),
                        &format!(
                            "expected ',' or ']', but got {}",
                            crate::py::repr(token.id())
                        ),
                        token.start,
                    ));
                }
            }
            let token = self.peek_token()?;
            if token.kind == Kind::Key {
                self.state = Some(State::FlowSequenceEntryMappingKey);
                return Ok(Event {
                    kind: EventKind::MappingStart {
                        anchor: None,
                        tag: None,
                    },
                    start: token.start,
                });
            } else if token.kind != Kind::FlowSequenceEnd {
                self.states.push(State::FlowSequenceEntry);
                return self.parse_node(false, false);
            }
        }
        let token = self.get_token()?;
        self.pop_state();
        self.marks.pop();
        Ok(Event {
            kind: EventKind::SequenceEnd,
            start: token.start,
        })
    }

    fn parse_flow_sequence_entry_mapping_key(&mut self) -> Result<Event> {
        let token = self.get_token()?;
        if !self
            .check_token(|k| matches!(k, Kind::Value | Kind::FlowEntry | Kind::FlowSequenceEnd))?
        {
            self.states.push(State::FlowSequenceEntryMappingValue);
            return self.parse_node(false, false);
        }
        self.state = Some(State::FlowSequenceEntryMappingValue);
        Ok(empty_scalar(token.end))
    }

    fn parse_flow_sequence_entry_mapping_value(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        if token.kind == Kind::Value {
            let token = self.get_token()?;
            if !self.check_token(|k| matches!(k, Kind::FlowEntry | Kind::FlowSequenceEnd))? {
                self.states.push(State::FlowSequenceEntryMappingEnd);
                return self.parse_node(false, false);
            }
            self.state = Some(State::FlowSequenceEntryMappingEnd);
            return Ok(empty_scalar(token.end));
        }
        self.state = Some(State::FlowSequenceEntryMappingEnd);
        Ok(empty_scalar(token.start))
    }

    fn parse_flow_mapping_key(&mut self, first: bool) -> Result<Event> {
        if !self.check_token(|k| *k == Kind::FlowMappingEnd)? {
            if !first {
                let token = self.peek_token()?;
                if token.kind == Kind::FlowEntry {
                    self.get_token()?;
                } else {
                    return Err(self.error(
                        Some("while parsing a flow mapping"),
                        self.marks.last().copied(),
                        &format!(
                            "expected ',' or '}}', but got {}",
                            crate::py::repr(token.id())
                        ),
                        token.start,
                    ));
                }
            }
            let token = self.peek_token()?;
            if token.kind == Kind::Key {
                let token = self.get_token()?;
                if !self.check_token(|k| {
                    matches!(k, Kind::Value | Kind::FlowEntry | Kind::FlowMappingEnd)
                })? {
                    self.states.push(State::FlowMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = Some(State::FlowMappingValue);
                return Ok(empty_scalar(token.end));
            } else if self.processing_version() > (1, 1) && token.kind == Kind::Value {
                self.state = Some(State::FlowMappingValue);
                return Ok(empty_scalar(token.end));
            } else if token.kind != Kind::FlowMappingEnd {
                self.states.push(State::FlowMappingEmptyValue);
                return self.parse_node(false, false);
            }
        }
        let token = self.get_token()?;
        self.pop_state();
        self.marks.pop();
        Ok(Event {
            kind: EventKind::MappingEnd,
            start: token.start,
        })
    }

    fn parse_flow_mapping_value(&mut self) -> Result<Event> {
        let token = self.peek_token()?;
        if token.kind == Kind::Value {
            let token = self.get_token()?;
            if !self.check_token(|k| matches!(k, Kind::FlowEntry | Kind::FlowMappingEnd))? {
                self.states.push(State::FlowMappingKey);
                return self.parse_node(false, false);
            }
            self.state = Some(State::FlowMappingKey);
            return Ok(empty_scalar(token.end));
        }
        self.state = Some(State::FlowMappingKey);
        Ok(empty_scalar(token.start))
    }
}

fn empty_scalar(mark: Mark) -> Event {
    Event {
        kind: EventKind::Scalar {
            anchor: None,
            tag: None,
            implicit: (true, false),
            value: String::new(),
        },
        start: mark,
    }
}

/// A tag's suffix with `%XX` escapes decoded (again, after the scanner), as
/// ruamel.yaml's `Tag.uri_decoded_suffix`.
fn uri_decoded(suffix: &str) -> Result<String> {
    let chars: Vec<char> = suffix.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let hex: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        let code = (!hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(&hex, 16).ok())
            .flatten()
            .ok_or_else(|| {
                Error::new(
                    "ValueError",
                    format!(
                        "invalid literal for int() with base 16: {}",
                        crate::py::repr(&hex)
                    ),
                )
            })?;
        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
        i += 2;
    }
    Ok(out)
}
