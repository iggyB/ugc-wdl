//! LALR(1) parser and contextual lexer that behave exactly like the ones miniwdl gets
//! from Lark, driven by tables generated from miniwdl's grammar (`tables.rs`).
//!
//! Reproducing Lark rather than the grammar is what makes documents load or fail as
//! they do in miniwdl, quirks included:
//!
//! - The lexer only tries the terminals the parser can accept in its current state,
//!   in Lark's priority order, and takes the first that matches (not the longest).
//!   The state is the one after the previous token was shifted, before the
//!   reductions the next token causes, as in Lark.
//! - A keyword is produced only when a name-like terminal matches the keyword
//!   exactly, via Lark's "unless" callbacks. Where no name is acceptable, a keyword
//!   also matches as a prefix (`taskfoo` lexes as `task` `foo`).
//! - Trees are shaped as Lark shapes them (filtered tokens, inlined `_rules`,
//!   `?rules` that pass a single child through) and get the same source positions.
//!
//! Instead of building a tree and transforming it afterwards, the parser hands each
//! shaped node to a [`Builder`] as soon as the rule is reduced. Reductions happen in
//! the same post-order as Lark's transformer visits nodes, so a builder that carries
//! the first error upwards reports what miniwdl reports.

use crate::error::{Error, ErrorKind, Pos};

pub(crate) struct Grammar {
    /// Terminals by id, sorted by name, with `$END` last.
    pub terminals: &'static [Terminal],
    /// Nonterminal names; nonterminal `i` has symbol id `terminals.len() + i`.
    pub nonterminals: &'static [&'static str],
    pub rules: &'static [Rule],
    /// Actions per state, sorted by symbol id.
    pub states: &'static [&'static [(u16, Action)]],
    /// The contextual lexer for each state.
    pub state_lexer: &'static [u16],
    pub lexers: &'static [Lexer],
    /// Terminals the lexer skips (spaces, newlines, comments).
    pub ignore: &'static [u16],
    pub start: u16,
    pub end: u16,
    pub end_terminal: u16,
}

pub(crate) struct Terminal {
    pub name: &'static str,
    pub pattern: Pattern,
}

pub(crate) enum Pattern {
    Str(&'static str),
    Re(Matcher),
    End,
}

/// Hand-written equivalents of the regular expressions in miniwdl's grammar, each
/// returning what Python's `re.match` would match.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Matcher {
    /// `INT`: `[0-9]+`
    Int,
    /// `SIGNED_INT`: `[+-]?[0-9]+`
    SignedInt,
    /// `FLOAT`: `INT _EXP | DECIMAL _EXP?`
    Float,
    /// `SIGNED_FLOAT`: `[+-]? FLOAT`
    SignedFloat,
    /// `ESCAPED_STRING`: `".*?(?<!\\)(\\\\)*?"`
    EscapedString,
    /// `ESCAPED_STRING1`: `'(\\\\|\\'|[^'])*'`
    EscapedString1,
    /// `NEWLINE`: `(\r?\n)+`
    Newline,
    /// `_EITHER_DELIM`: `~{` or `${`
    EitherDelim,
    /// Text in a single-quoted string
    String1Fragment,
    /// Text in a double-quoted string
    String2Fragment,
    /// Text in a `command { }`
    Command1Fragment,
    /// Text in a `command <<< >>>`
    Command2Fragment,
    /// `CNAME`: `[a-zA-Z][a-zA-Z0-9_]*`
    Cname,
    /// `SPACE`: `[ \t]+`
    Space,
    /// `COMMENT`: `[ \t]*#[^\r\n]*`
    Comment,
    /// The version number after `version`: `[^ \t\r\n]+`
    NonSpace,
    /// `/'/`
    SingleQuote,
    /// `/"/`
    DoubleQuote,
    /// `/<<</`, opening a WDL 1.2 multi-line string
    TripleLt,
    /// `/>>>/`, closing it
    TripleGt,
}

/// The terminals one parser state accepts, in the order Lark tries them.
pub(crate) struct Lexer {
    pub order: &'static [u16],
    /// For a terminal matching a keyword exactly: `(terminal, [(keyword, keyword
    /// terminal)])`. Keywords handled this way are not in `order`.
    pub unless: &'static [(u16, &'static [(&'static str, u16)])],
}

pub(crate) struct Rule {
    /// Symbol id of the rule's nonterminal.
    pub origin: u16,
    /// Tree name: the alias, else the nonterminal's name.
    pub name: &'static str,
    /// Number of symbols in the expansion.
    pub len: u16,
    /// Pass a single remaining child through instead of making a tree (`?rule`).
    pub expand1: bool,
    /// Children kept in the tree, and whether each is an inlined `_rule` whose
    /// own children are spliced in.
    pub keep: &'static [(u16, bool)],
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Action {
    Shift(u16),
    Reduce(u16),
}

/// A token, with Lark's source position (1-based lines and character columns, end
/// exclusive).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Token<'a> {
    pub term: u16,
    pub text: &'a str,
    pub pos: Pos,
}

/// Receives the shaped parse tree bottom-up.
pub(crate) trait Builder<'a> {
    type Value;
    fn token(&mut self, grammar: &Grammar, token: Token<'a>) -> Self::Value;
    /// A new tree. `origin` is the rule's nonterminal, `name` the tree's name
    /// (which differs for aliased alternatives). `pos` is `None` for a tree with
    /// no tokens in it, whose position miniwdl can't read.
    fn tree(
        &mut self,
        origin: &'static str,
        name: &'static str,
        children: Vec<Self::Value>,
        pos: Option<Pos>,
    ) -> Self::Value;
}

/// Parser stack depth beyond which input is rejected rather than risk exhausting
/// the native stack on deeply nested expressions. miniwdl gives up much earlier,
/// with a Python RecursionError at a few hundred levels.
const MAX_STACK: usize = 10_000;

/// How deep the trees may be, for the same reason. The grammar's operators are
/// left-recursive, so `a + b + c + ...` nests a tree for each `+` while the
/// parser's stack stays short: only this limit stops a long chain.
const MAX_DEPTH: u32 = 10_000;

/// Parse `text` (which should end with a newline, as miniwdl ensures) and return
/// the builder's value for the start symbol, plus the comment tokens.
pub(crate) fn parse<'a, B: Builder<'a>>(
    grammar: &Grammar,
    text: &'a str,
    builder: &mut B,
) -> Result<(B::Value, Vec<Token<'a>>), Error> {
    let mut lexer = Lex::new(grammar, text);
    let mut states: Vec<u16> = vec![grammar.start];
    let mut values: Vec<(Node<B::Value>, Meta)> = Vec::new();
    // Lark positions the end marker at the last token
    let mut last_pos = Pos {
        line: 1,
        column: 1,
        end_line: 1,
        end_column: 1,
    };
    loop {
        let state = *states.last().unwrap();
        let token = lexer.next(state)?;
        if let Some(t) = &token {
            last_pos = t.pos;
        }
        let (term, is_end) = match &token {
            Some(t) => (t.term, false),
            None => (grammar.end_terminal, true),
        };
        loop {
            let state = *states.last().unwrap();
            let Some(action) = lookup(grammar, state, term) else {
                return Err(unexpected_token(grammar, state, token.as_ref(), last_pos));
            };
            match action {
                Action::Shift(next) => {
                    let token = token.expect("the end marker is never shifted");
                    states.push(next);
                    if states.len() > MAX_STACK {
                        return Err(Error::new(
                            ErrorKind::Syntax,
                            token.pos,
                            "document is nested too deeply",
                        ));
                    }
                    let meta = Meta::token(token.pos);
                    values.push((Node::Leaf(builder.token(grammar, token)), meta));
                    break;
                }
                Action::Reduce(r) => {
                    let rule = &grammar.rules[r as usize];
                    let n = rule.len as usize;
                    states.truncate(states.len() - n);
                    let raw = values.split_off(values.len() - n);
                    let reduced = reduce(grammar, rule, raw, builder);
                    if reduced.1.depth > MAX_DEPTH {
                        return Err(Error::new(
                            ErrorKind::Syntax,
                            reduced.1.own.unwrap_or(last_pos),
                            "document is nested too deeply",
                        ));
                    }
                    values.push(reduced);
                    let origin = rule.origin;
                    let Some(Action::Shift(goto)) =
                        lookup(grammar, *states.last().unwrap(), origin)
                    else {
                        unreachable!("LALR goto after reduce");
                    };
                    states.push(goto);
                    if is_end && goto == grammar.end {
                        let (node, _) = values.pop().unwrap();
                        let Node::Leaf(value) = node else {
                            unreachable!("start symbol is not inlined");
                        };
                        return Ok((value, lexer.comments));
                    }
                }
            }
        }
    }
}

fn lookup(grammar: &Grammar, state: u16, symbol: u16) -> Option<Action> {
    let actions = grammar.states[state as usize];
    actions
        .binary_search_by_key(&symbol, |&(s, _)| s)
        .ok()
        .map(|i| actions[i].1)
}

enum Node<V> {
    Leaf(V),
    /// An inlined `_rule`, whose children the parent splices in.
    Inline(Vec<V>),
}

/// Lark's position bookkeeping for one stack entry (`propagate_positions=True`).
#[derive(Clone, Copy)]
struct Meta {
    is_token: bool,
    /// The node's own position, which transformer methods see. `None` when empty.
    own: Option<Pos>,
    /// The span including tokens of `?rules` that passed this node through, which
    /// is what the parent's position is computed from.
    container: Option<Pos>,
    /// How many trees deep the node is (a token: 0).
    depth: u32,
}

impl Meta {
    fn token(pos: Pos) -> Meta {
        Meta {
            is_token: true,
            own: Some(pos),
            container: Some(pos),
            depth: 0,
        }
    }
}

fn reduce<'a, B: Builder<'a>>(
    grammar: &Grammar,
    rule: &Rule,
    raw: Vec<(Node<B::Value>, Meta)>,
    builder: &mut B,
) -> (Node<B::Value>, Meta) {
    // PropagatePositions: from the first to the last child with a position,
    // including filtered-out tokens.
    let first = raw.iter().find_map(|(_, m)| m.container);
    let last = raw.iter().rev().find_map(|(_, m)| m.container);
    let span = first.zip(last).map(|(f, l)| Pos {
        line: f.line,
        column: f.column,
        end_line: l.end_line,
        end_column: l.end_column,
    });

    let depth = raw.iter().map(|(_, m)| m.depth).max().unwrap_or(0);

    let mut raw: Vec<Option<(Node<B::Value>, Meta)>> = raw.into_iter().map(Some).collect();
    let mut children = Vec::with_capacity(rule.keep.len());
    let mut single_meta = None;
    for &(i, expand) in rule.keep {
        let (node, meta) = raw[i as usize].take().expect("each child is kept once");
        match node {
            Node::Leaf(value) => {
                debug_assert!(!expand);
                children.push(value);
                single_meta = Some(meta);
            }
            Node::Inline(values) => {
                debug_assert!(expand);
                children.extend(values);
            }
        }
    }

    if rule.expand1 && children.len() == 1 {
        // ExpandSingleChild: the child stands in for this rule. Its own position
        // stays; its container grows to this rule's tokens.
        let value = children.pop().unwrap();
        let mut meta = single_meta.expect("expand1 rules don't inline");
        if !meta.is_token && span.is_some() {
            if meta.own.is_none() {
                meta.own = span;
            }
            meta.container = span;
        }
        return (Node::Leaf(value), meta);
    }
    let meta = Meta {
        is_token: false,
        own: span,
        container: span,
        depth,
    };
    if rule.name.starts_with('_') {
        return (Node::Inline(children), meta);
    }
    let origin = grammar.nonterminals[rule.origin as usize - grammar.terminals.len()];
    (
        Node::Leaf(builder.tree(origin, rule.name, children, span)),
        Meta {
            depth: depth + 1,
            ..meta
        },
    )
}

fn unexpected_token(grammar: &Grammar, state: u16, token: Option<&Token>, last: Pos) -> Error {
    let expected = expected_terminals(grammar, state);
    match token {
        Some(t) => Error::new(
            ErrorKind::Syntax,
            Pos {
                end_line: t.pos.line,
                end_column: t.pos.column,
                ..t.pos
            },
            format!(
                "Unexpected token {} at line {}, column {}. Expected one of: {}",
                describe(grammar, t),
                t.pos.line,
                t.pos.column,
                expected
            ),
        ),
        None => Error::new(
            ErrorKind::Syntax,
            Pos {
                end_line: last.line,
                end_column: last.column,
                ..last
            },
            format!("Unexpected end-of-input. Expected one of: {expected}"),
        ),
    }
}

fn describe(grammar: &Grammar, t: &Token) -> String {
    let name = grammar.terminals[t.term as usize].name;
    format!("{name} {:?}", t.text)
}

/// The terminals a state accepts, for error messages: keywords and punctuation as
/// written, others by name.
fn expected_terminals(grammar: &Grammar, state: u16) -> String {
    let mut names: Vec<String> = grammar.states[state as usize]
        .iter()
        .filter(|(sym, _)| (*sym as usize) < grammar.terminals.len())
        .map(|(sym, _)| {
            let t = &grammar.terminals[*sym as usize];
            match t.pattern {
                Pattern::Str(s) => format!("{s:?}"),
                Pattern::Re(Matcher::SingleQuote) => "\"'\"".to_string(),
                Pattern::Re(Matcher::DoubleQuote) => "'\"'".to_string(),
                Pattern::Re(Matcher::EitherDelim) => "\"~{\"".to_string(),
                Pattern::Re(Matcher::TripleLt) => "\"<<<\"".to_string(),
                Pattern::Re(Matcher::TripleGt) => "\">>>\"".to_string(),
                Pattern::Re(_) => t.name.to_string(),
                Pattern::End => "end of input".to_string(),
            }
        })
        .collect();
    names.sort();
    names.dedup();
    names.join(", ")
}

/// Lark's contextual lexer over the whole text.
struct Lex<'g, 'a> {
    grammar: &'g Grammar,
    text: &'a str,
    /// Byte offset of the next token.
    pos: usize,
    /// Lark's line counter: character offset, line, and character offset of the
    /// line's start.
    char_pos: u32,
    line: u32,
    line_start: u32,
    comment_terminal: Option<u16>,
    comments: Vec<Token<'a>>,
    /// Memo for `ESCAPED_STRING1` when it needs backtracking (see
    /// [`escaped_string1_table`]).
    escaped_string1: Option<Vec<u32>>,
}

impl<'g, 'a> Lex<'g, 'a> {
    fn new(grammar: &'g Grammar, text: &'a str) -> Self {
        Lex {
            grammar,
            text,
            pos: 0,
            char_pos: 0,
            line: 1,
            line_start: 0,
            comment_terminal: grammar
                .terminals
                .iter()
                .position(|t| t.name == "COMMENT")
                .map(|i| i as u16),
            comments: Vec::new(),
            escaped_string1: None,
        }
    }

    fn current_position(&self) -> (u32, u32) {
        (self.line, self.char_pos - self.line_start + 1)
    }

    /// The next token that isn't ignored, lexed with `state`'s lexer; `None` at the
    /// end of the text.
    fn next(&mut self, state: u16) -> Result<Option<Token<'a>>, Error> {
        let grammar = self.grammar;
        let lexer = &grammar.lexers[grammar.state_lexer[state as usize] as usize];
        while self.pos < self.text.len() {
            let mut found = None;
            for &term in lexer.order {
                if let Some(len) = self.match_terminal(term) {
                    found = Some((term, len));
                    break;
                }
            }
            let Some((matched, len)) = found else {
                return Err(self.no_terminal_matches(state));
            };
            let text = &self.text[self.pos..self.pos + len];
            // UnlessCallback: a keyword matched exactly by a name-like terminal.
            let mut term = matched;
            if let Some((_, words)) = lexer.unless.iter().find(|(t, _)| *t == matched)
                && let Some((_, keyword)) = words.iter().find(|(w, _)| *w == text)
            {
                term = *keyword;
            }
            let pos = self.advance(len);
            let token = Token { term, text, pos };
            if grammar.ignore.contains(&matched) {
                if Some(matched) == self.comment_terminal {
                    self.comments.push(token);
                }
                continue;
            }
            return Ok(Some(token));
        }
        Ok(None)
    }

    /// Consume `len` bytes and return their position.
    fn advance(&mut self, len: usize) -> Pos {
        let text = &self.text[self.pos..self.pos + len];
        let (line, column) = (self.line, self.char_pos - self.line_start + 1);
        let chars = text.chars().count() as u32;
        if let Some(last_nl) = text.rfind('\n') {
            self.line += text.bytes().filter(|&b| b == b'\n').count() as u32;
            self.line_start = self.char_pos + text[..last_nl].chars().count() as u32 + 1;
        }
        self.char_pos += chars;
        self.pos += len;
        Pos {
            line,
            column,
            end_line: self.line,
            end_column: self.char_pos - self.line_start + 1,
        }
    }

    fn no_terminal_matches(&self, state: u16) -> Error {
        let c = self.text[self.pos..].chars().next().unwrap_or(' ');
        let (line, column) = self.current_position();
        Error::new(
            ErrorKind::Syntax,
            Pos {
                line,
                column,
                end_line: line,
                end_column: column,
            },
            format!(
                "No terminal matches {c:?} in the current parser context, at line {line} col \
                 {column}. Expected one of: {}",
                expected_terminals(self.grammar, state)
            ),
        )
    }

    /// Length in bytes of `term`'s match at the current position, if any.
    fn match_terminal(&mut self, term: u16) -> Option<usize> {
        let b = self.text.as_bytes();
        let i = self.pos;
        let len = match self.grammar.terminals[term as usize].pattern {
            Pattern::Str(s) => b[i..].starts_with(s.as_bytes()).then_some(s.len()),
            Pattern::End => None,
            Pattern::Re(Matcher::EscapedString1) => self.escaped_string1(i),
            Pattern::Re(m) => match_regex(m, b, i),
        };
        len.filter(|&n| n > 0)
    }

    fn escaped_string1(&mut self, i: usize) -> Option<usize> {
        let b = self.text.as_bytes();
        if b.get(i) != Some(&b'\'') {
            return None;
        }
        // Usually the greedy path finds the closing quote...
        let mut j = i + 1;
        while j < b.len() {
            match b[j] {
                b'\'' => return Some(j + 1 - i),
                b'\\' if matches!(b.get(j + 1), Some(b'\\' | b'\'')) => j += 2,
                _ => j += 1,
            }
        }
        // ...otherwise Python backtracks, which the memo reproduces in linear time.
        let table = self
            .escaped_string1
            .get_or_insert_with(|| escaped_string1_table(b));
        match table[i + 1] {
            0 => None,
            end => Some(end as usize - i),
        }
    }
}

fn is_digit(b: &[u8], i: usize) -> bool {
    b.get(i).is_some_and(u8::is_ascii_digit)
}

fn digits(b: &[u8], i: usize) -> usize {
    b.get(i..)
        .map_or(0, |s| s.iter().take_while(|c| c.is_ascii_digit()).count())
}

fn sign(b: &[u8], i: usize) -> usize {
    usize::from(matches!(b.get(i), Some(b'+' | b'-')))
}

/// `(e|E)[+-]?[0-9]+` at `i`, or 0.
fn exponent(b: &[u8], i: usize) -> usize {
    if !matches!(b.get(i), Some(b'e' | b'E')) {
        return 0;
    }
    let s = sign(b, i + 1);
    match digits(b, i + 1 + s) {
        0 => 0,
        d => 1 + s + d,
    }
}

/// Lark's FLOAT: `[0-9]+(e|E)[+-]?[0-9]+ | ([0-9]+\.([0-9]+)? | \.[0-9]+)((e|E)[+-]?[0-9]+)?`,
/// first alternative first.
fn float(b: &[u8], i: usize) -> Option<usize> {
    let int = digits(b, i);
    if int > 0 {
        let e = exponent(b, i + int);
        if e > 0 {
            return Some(int + e);
        }
        if b.get(i + int) == Some(&b'.') {
            let frac = i + int + 1;
            let end = frac + digits(b, frac);
            return Some(end + exponent(b, end) - i);
        }
        return None;
    }
    if b.get(i) == Some(&b'.') && is_digit(b, i + 1) {
        let end = i + 1 + digits(b, i + 1);
        return Some(end + exponent(b, end) - i);
    }
    None
}

/// `x(?=[^{])`: the next byte exists and isn't `{`.
fn not_brace_after(b: &[u8], i: usize) -> bool {
    b.get(i + 1).is_some_and(|&c| c != b'{')
}

/// Length of `m`'s match at `i` (possibly 0 for no match). Working on bytes is
/// exact: every character the patterns single out is ASCII, and UTF-8 continuation
/// bytes never are.
fn match_regex(m: Matcher, b: &[u8], i: usize) -> Option<usize> {
    let at = |j: usize| b.get(j).copied();
    let n = match m {
        Matcher::Int => digits(b, i),
        Matcher::SignedInt => {
            let s = sign(b, i);
            match digits(b, i + s) {
                0 => 0,
                d => s + d,
            }
        }
        Matcher::Float => return float(b, i),
        Matcher::SignedFloat => {
            let s = sign(b, i);
            return float(b, i + s).map(|n| n + s);
        }
        Matcher::EscapedString => return escaped_string(b, i),
        Matcher::EscapedString1 => unreachable!("needs the lexer's memo"),
        Matcher::Newline => {
            let mut j = i;
            loop {
                match (at(j), at(j + 1)) {
                    (Some(b'\n'), _) => j += 1,
                    (Some(b'\r'), Some(b'\n')) => j += 2,
                    _ => break,
                }
            }
            j - i
        }
        Matcher::EitherDelim => {
            if matches!(at(i), Some(b'~' | b'$')) && at(i + 1) == Some(b'{') {
                2
            } else {
                0
            }
        }
        Matcher::String1Fragment | Matcher::String2Fragment => {
            let quote = if matches!(m, Matcher::String1Fragment) {
                b'\''
            } else {
                b'"'
            };
            let mut j = i;
            while let Some(c) = at(j) {
                j += match c {
                    b'\\' if at(j + 1) == Some(b'\\') || at(j + 1) == Some(quote) => 2,
                    b'$' | b'~' if not_brace_after(b, j) => 1,
                    b'$' | b'~' => break,
                    c if c == quote => break,
                    _ => 1,
                };
            }
            j - i
        }
        Matcher::Command1Fragment => {
            let mut j = i;
            while let Some(c) = at(j) {
                j += match c {
                    b'$' | b'~' if not_brace_after(b, j) => 1,
                    b'$' | b'~' | b'}' => break,
                    _ => 1,
                };
            }
            j - i
        }
        Matcher::Command2Fragment => {
            let mut j = i;
            while let Some(c) = at(j) {
                j += match c {
                    // `>>(?=[^>])`, then `>(?=[^>])`
                    b'>' if at(j + 1) == Some(b'>') && at(j + 2).is_some_and(|c| c != b'>') => 2,
                    b'>' if at(j + 1).is_some_and(|c| c != b'>') => 1,
                    b'~' if not_brace_after(b, j) => 1,
                    b'>' | b'~' => break,
                    _ => 1,
                };
            }
            j - i
        }
        Matcher::Cname => {
            if at(i).is_some_and(|c| c.is_ascii_alphabetic()) {
                1 + b[i + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
                    .count()
            } else {
                0
            }
        }
        Matcher::Space => b[i..]
            .iter()
            .take_while(|c| matches!(c, b' ' | b'\t'))
            .count(),
        Matcher::Comment => {
            let ws = b[i..]
                .iter()
                .take_while(|c| matches!(c, b' ' | b'\t'))
                .count();
            if at(i + ws) != Some(b'#') {
                0
            } else {
                ws + 1
                    + b[i + ws + 1..]
                        .iter()
                        .take_while(|c| !matches!(c, b'\r' | b'\n'))
                        .count()
            }
        }
        Matcher::NonSpace => b[i..]
            .iter()
            .take_while(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n'))
            .count(),
        Matcher::SingleQuote => usize::from(at(i) == Some(b'\'')),
        Matcher::DoubleQuote => usize::from(at(i) == Some(b'"')),
        Matcher::TripleLt => 3 * usize::from(b[i..].starts_with(b"<<<")),
        Matcher::TripleGt => 3 * usize::from(b[i..].starts_with(b">>>")),
    };
    Some(n)
}

/// `".*?(?<!\\)(\\\\)*?"`: up to the first `"` on the same line that follows an even
/// run of backslashes.
fn escaped_string(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'"') {
        return None;
    }
    // `p` is where the lazy `.*?` stops; it may stop only after a non-backslash.
    let mut p = i + 1;
    loop {
        if b[p - 1] != b'\\' {
            let run = b[p..].iter().take_while(|&&c| c == b'\\').count();
            if run % 2 == 0 && b.get(p + run) == Some(&b'"') {
                return Some(p + run + 1 - i);
            }
        }
        // `.` consumes one more character, but not a newline.
        match b.get(p) {
            None | Some(b'\n') => return None,
            Some(_) => p += 1,
        }
    }
}

/// For `ESCAPED_STRING1` = `'(?:\\\\|\\'|[^'])*'`: entry `p` is the end (exclusive)
/// of the match whose body starts at `p`, or 0 if there is none. This is the
/// result of Python's backtracking search, which prefers a two-character escape
/// over a lone backslash and more repetitions over fewer, computed right to left.
fn escaped_string1_table(b: &[u8]) -> Vec<u32> {
    let n = b.len();
    let mut f = vec![0u32; n + 2];
    for p in (0..n).rev() {
        f[p] = match b[p] {
            b'\'' => (p + 1) as u32,
            b'\\' if matches!(b.get(p + 1), Some(b'\\' | b'\'')) => {
                if f[p + 2] != 0 {
                    f[p + 2]
                } else {
                    f[p + 1]
                }
            }
            _ => f[p + 1],
        };
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(matcher: Matcher, s: &str) -> Option<usize> {
        match_regex(matcher, s.as_bytes(), 0).filter(|&n| n > 0)
    }

    #[test]
    fn numbers() {
        assert_eq!(m(Matcher::Int, "123abc"), Some(3));
        assert_eq!(m(Matcher::SignedInt, "-12"), Some(3));
        assert_eq!(m(Matcher::SignedInt, "-x"), None);
        assert_eq!(m(Matcher::Float, "1e5.3"), Some(3));
        assert_eq!(m(Matcher::Float, "1.e"), Some(2));
        assert_eq!(m(Matcher::Float, "1.5e+3x"), Some(6));
        assert_eq!(m(Matcher::Float, ".5"), Some(2));
        assert_eq!(m(Matcher::Float, "."), None);
        assert_eq!(m(Matcher::Float, "12"), None);
        assert_eq!(m(Matcher::SignedFloat, "+.5e-1"), Some(6));
    }

    #[test]
    fn escaped_strings() {
        assert_eq!(escaped_string(br#""a\"b" x"#, 0), Some(6));
        assert_eq!(escaped_string(br#""a\\" x"#, 0), Some(5));
        assert_eq!(escaped_string(b"\"a\nb\"", 0), None);
        let t = escaped_string1_table(br"'a\'");
        assert_eq!(t[1], 4, "Python backtracks to a lone backslash");
        let t = escaped_string1_table(br"'a\\'b'");
        assert_eq!(t[1], 5);
    }

    #[test]
    fn fragments() {
        assert_eq!(m(Matcher::String2Fragment, r#"ab\"c"d"#), Some(5));
        assert_eq!(m(Matcher::String2Fragment, "a$b~{"), Some(3));
        assert_eq!(m(Matcher::String2Fragment, "a$"), Some(1));
        assert_eq!(m(Matcher::Command1Fragment, "echo ${x}"), Some(5));
        assert_eq!(m(Matcher::Command1Fragment, "a } b"), Some(2));
        assert_eq!(m(Matcher::Command2Fragment, "a >> b >>> c"), Some(7));
        assert_eq!(m(Matcher::Command2Fragment, "a >>"), Some(2));
        assert_eq!(m(Matcher::Comment, "  # hi\nx"), Some(6));
        assert_eq!(m(Matcher::Cname, "a_1-b"), Some(3));
    }
}
