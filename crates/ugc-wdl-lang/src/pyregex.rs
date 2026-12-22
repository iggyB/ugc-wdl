//! `sub()` as miniwdl implements it, with Python's `regex` module in POSIX mode:
//! each match is the leftmost-longest one, and the replacement is a Python
//! template (`\1`, `\g<name>`).
//!
//! Patterns are translated from Python's syntax to that of Rust's `regex-syntax`
//! and run on `regex-automata`: a leftmost-first search finds where the next match
//! starts, then an anchored search that keeps going past the first match finds the
//! longest match there, with the groups of the highest-priority way of matching
//! it (which is what the `regex` module reports).
//!
//! Known differences: backreferences, look-around, atomic groups, possessive
//! quantifiers and a few other extensions aren't supported (they're errors, with
//! different messages); `$` also matches before interior newlines when the text
//! ends with a newline; and a repeated group that can match the empty string may
//! report a different last iteration.

use regex_automata::nfa::thompson::pikevm::PikeVM;
use regex_automata::util::syntax;
use regex_automata::{Anchored, Input, MatchKind, meta};

/// A pattern compiled for POSIX (leftmost-longest) matching.
struct Posix {
    /// finds where the next match starts
    finder: meta::Regex,
    /// finds the longest match from there
    longest: PikeVM,
}

impl Posix {
    fn new(pattern: &str, ends_with_newline: bool) -> Result<Posix, String> {
        let translated = translate(pattern, ends_with_newline)?;
        let syntax = syntax::Config::new().unicode(true).utf8(true);
        let finder = meta::Regex::builder()
            .syntax(syntax)
            .build(&translated)
            .map_err(|e| unsupported(&e.to_string()))?;
        let longest = PikeVM::builder()
            .syntax(syntax)
            .configure(PikeVM::config().match_kind(MatchKind::All))
            .build(&translated)
            .map_err(|e| unsupported(&e.to_string()))?;
        Ok(Posix { finder, longest })
    }

    /// The leftmost-longest match starting at or after `from`, as its start and
    /// end, with its groups in `caps`.
    fn find(
        &self,
        input: &str,
        from: usize,
        cache: &mut regex_automata::nfa::thompson::pikevm::Cache,
        caps: &mut regex_automata::util::captures::Captures,
    ) -> Option<(usize, usize)> {
        let m = self.finder.find(Input::new(input).range(from..))?;
        let start = m.start();
        let anchored = Input::new(input).range(start..).anchored(Anchored::Yes);
        self.longest.search(cache, &anchored, caps);
        Some((start, caps.get_match().map_or(m.end(), |m| m.end())))
    }
}

/// Python's `regex.compile(pattern, flags=regex.POSIX).sub(repl, input)`, or the
/// text of the Python error it raises.
pub fn sub(input: &str, pattern: &str, repl: &str) -> Result<String, String> {
    let re = Posix::new(pattern, input.ends_with('\n'))?;
    let template = Template::parse(repl, &re.longest)?;

    let mut cache = re.longest.create_cache();
    let mut caps = re.longest.create_captures();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0; // input copied to `out` up to here
    let mut pos = 0; // where the next search starts
    let mut after_empty = false; // whether the last match was empty (at `pos`)
    while pos <= input.len() {
        let mut from = pos;
        if after_empty {
            // an empty match here was the longest, so the next is further on
            match input[pos..].chars().next() {
                Some(c) => from = pos + c.len_utf8(),
                None => break,
            }
        }
        let Some((start, end)) = re.find(input, from, &mut cache, &mut caps) else {
            break;
        };
        out.push_str(&input[copied..start]);
        template.expand(input, &caps, &mut out)?;
        copied = end;
        after_empty = start == end;
        pos = end;
    }
    out.push_str(&input[copied..]);
    Ok(out)
}

/// Python's `regex.compile(pattern, flags=regex.POSIX).search(input)`: the text
/// of the leftmost-longest match, if any, or the text of the Python error.
pub fn search(input: &str, pattern: &str) -> Result<Option<String>, String> {
    let re = Posix::new(pattern, input.ends_with('\n'))?;
    let mut cache = re.longest.create_cache();
    let mut caps = re.longest.create_captures();
    Ok(re
        .find(input, 0, &mut cache, &mut caps)
        .map(|(start, end)| input[start..end].to_string()))
}

/// Python's `regex.compile(pattern, flags=regex.POSIX).fullmatch(input)`: whether
/// the whole input matches, or the text of the Python error.
pub fn fullmatch(input: &str, pattern: &str) -> Result<bool, String> {
    let translated = translate(pattern, false)?;
    let syntax = syntax::Config::new().unicode(true).utf8(true);
    let re = meta::Regex::builder()
        .syntax(syntax)
        .build(&format!(r"(?:{translated})\z"))
        .map_err(|e| unsupported(&e.to_string()))?;
    Ok(re
        .search(&Input::new(input).anchored(Anchored::Yes))
        .is_some())
}

fn unsupported(rust_error: &str) -> String {
    let first = rust_error.lines().next().unwrap_or_default();
    format!("unsupported regular expression: {first}")
}

/// Translate a Python regular expression to Rust's syntax. Python's `$` (outside
/// multi-line mode) matches at the end and before a newline ending the text, so
/// its translation depends on whether the text does.
fn translate(pattern: &str, ends_with_newline: bool) -> Result<String, String> {
    // inline flags like "(?i)" apply to the whole pattern wherever they are (the
    // regex module's version 0 behaviour), so find them first
    // (errors are reported by the second pass)
    let mut first = Translator::new(pattern, ends_with_newline, Flags::default());
    let _ = first.alternation(0);
    let global = first.global;
    let mut t = Translator::new(pattern, ends_with_newline, global);
    if global.i {
        t.out.push_str("(?i)");
    }
    if global.s {
        t.out.push_str("(?s)");
    }
    if global.m {
        t.out.push_str("(?m)");
    }
    t.alternation(0)?;
    Ok(t.out)
}

#[derive(Debug, Clone, Copy, Default)]
struct Flags {
    i: bool,
    m: bool,
    s: bool,
    x: bool,
    /// `(?a)`: `\d`, `\w`, `\s`, `\b` and the POSIX classes take ASCII only.
    a: bool,
}

/// What the `regex` module's `[[:name:]]` matches, as a class for the Rust
/// engine (whose own `[[:name:]]` is ASCII only): worked out by matching each
/// against every character with regex 2026.11.18. `digit`, `xdigit` and the
/// digits of `alnum` are ASCII there too, unlike the rest.
fn posix_class(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => r"\p{Alphabetic}",
        "alnum" => r"\p{Alphabetic}0-9",
        "digit" => "0-9",
        "lower" => r"\p{Lowercase}",
        "upper" => r"\p{Uppercase}",
        "space" => r"\p{White_Space}",
        "blank" => r"\p{Zs}\t",
        "punct" => r"[\p{P}\p{S}]--\p{Alphabetic}",
        "graph" => r"^\p{White_Space}\p{Cc}\p{Cn}",
        "print" => r"[^\p{White_Space}\p{Cc}\p{Cn}]\p{Zs}",
        "cntrl" => r"\p{Cc}",
        "xdigit" => "0-9A-Fa-f",
        "word" => r"\p{Alphabetic}\p{M}\p{Nd}\p{Pc}\p{Join_Control}",
        _ => return None,
    })
}

/// `\d`, `\w` or `\s` (or their opposites) under `(?a)`, as a class.
fn ascii_class(escape: char) -> String {
    let members = match escape.to_ascii_lowercase() {
        'd' => "0-9",
        'w' => "0-9A-Za-z_",
        _ => r"\t\n\x0B\x0C\r\x20",
    };
    let not = if escape.is_ascii_uppercase() { "^" } else { "" };
    format!("[{not}{members}]")
}

struct Translator {
    p: Vec<char>,
    i: usize,
    out: String,
    ends_with_newline: bool,
    flags: Flags,
    global: Flags,
    groups: usize,
}

type Res<T> = Result<T, String>;

fn error<T>(msg: &str, pos: usize) -> Res<T> {
    Err(format!("{msg} at position {pos}"))
}

/// A character written so that Rust reads it literally, in or out of a class.
fn literal(c: char, out: &mut String) {
    if c.is_ascii_alphanumeric() || (!c.is_ascii() && !c.is_whitespace()) {
        out.push(c);
    } else {
        out.push_str(&format!("\\x{{{:x}}}", c as u32));
    }
}

impl Translator {
    fn new(pattern: &str, ends_with_newline: bool, flags: Flags) -> Translator {
        Translator {
            p: pattern.chars().collect(),
            i: 0,
            out: String::new(),
            ends_with_newline,
            flags,
            global: flags,
            groups: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.p.get(self.i).copied()
    }

    fn peek_at(&self, k: usize) -> Option<char> {
        self.p.get(self.i + k).copied()
    }

    fn alternation(&mut self, depth: usize) -> Res<()> {
        loop {
            self.sequence(depth)?;
            match self.peek() {
                Some('|') => {
                    self.i += 1;
                    self.out.push('|');
                }
                Some(')') if depth == 0 => return error("unbalanced parenthesis", self.i),
                _ => return Ok(()),
            }
        }
    }

    fn sequence(&mut self, depth: usize) -> Res<()> {
        // whether the last thing can be repeated, and whether it was a repeat
        let mut repeatable = false;
        let mut repeated = false;
        while let Some(c) = self.peek() {
            if self.flags.x && crate::py::is_space(c) {
                self.i += 1;
                continue;
            }
            if self.flags.x && c == '#' {
                while self.peek().is_some_and(|c| c != '\n') {
                    self.i += 1;
                }
                continue;
            }
            match c {
                '|' | ')' => return Ok(()),
                '*' | '+' | '?' => {
                    self.repeat_check(repeatable, repeated)?;
                    self.i += 1;
                    self.out.push(c);
                    self.repeat_suffix()?;
                    repeated = true;
                    repeatable = false;
                    continue;
                }
                '{' => {
                    if let Some(q) = self.counted_repeat()? {
                        self.repeat_check(repeatable, repeated)?;
                        self.out.push_str(&q);
                        self.repeat_suffix()?;
                        repeated = true;
                        repeatable = false;
                        continue;
                    }
                    self.i += 1;
                    literal('{', &mut self.out);
                }
                '(' => {
                    if !self.group(depth)? {
                        // a comment or flags: nothing to repeat
                        repeatable = false;
                        repeated = false;
                        continue;
                    }
                }
                '[' => self.class()?,
                '\\' => self.escape()?,
                '.' => {
                    self.i += 1;
                    self.out.push('.');
                }
                '^' => {
                    self.i += 1;
                    self.out.push('^');
                }
                '$' => {
                    self.i += 1;
                    self.out.push_str(if self.flags.m {
                        "$"
                    } else if self.ends_with_newline {
                        "(?m:$)"
                    } else {
                        "\\z"
                    });
                }
                c => {
                    self.i += 1;
                    literal(c, &mut self.out);
                }
            }
            repeatable = true;
            repeated = false;
        }
        Ok(())
    }

    fn repeat_check(&self, repeatable: bool, repeated: bool) -> Res<()> {
        if repeated {
            error("multiple repeat", self.i)
        } else if !repeatable {
            error("nothing to repeat", self.i)
        } else {
            Ok(())
        }
    }

    /// A lazy (`?`) or possessive (`+`) marker after a repeat.
    fn repeat_suffix(&mut self) -> Res<()> {
        match self.peek() {
            Some('?') => {
                self.i += 1;
                self.out.push('?');
                Ok(())
            }
            Some('+') => Err(unsupported("possessive quantifier")),
            _ => Ok(()),
        }
    }

    /// `{m}`, `{m,}`, `{,n}` or `{m,n}` at the current position, translated, or
    /// `None` where Python reads the brace literally.
    fn counted_repeat(&mut self) -> Res<Option<String>> {
        let start = self.i;
        let mut j = self.i + 1;
        let digits = |j: &mut usize| {
            let from = *j;
            while self.p.get(*j).is_some_and(|c| c.is_ascii_digit()) {
                *j += 1;
            }
            self.p[from..*j].iter().collect::<String>()
        };
        let min = digits(&mut j);
        let (max, comma) = if self.p.get(j) == Some(&',') {
            j += 1;
            (digits(&mut j), true)
        } else {
            (min.clone(), false)
        };
        if self.p.get(j) != Some(&'}') || (min.is_empty() && max.is_empty()) {
            return Ok(None);
        }
        let parse = |s: &str| s.parse::<u64>().ok();
        let lo = if min.is_empty() { Some(0) } else { parse(&min) };
        let hi = if max.is_empty() { None } else { parse(&max) };
        if let (Some(lo), Some(hi)) = (lo, hi)
            && lo > hi
        {
            return error("min repeat greater than max repeat", start + 1);
        }
        self.i = j + 1;
        let lo = lo.unwrap_or(u64::MAX);
        Ok(Some(match (comma, hi) {
            (false, _) => format!("{{{lo}}}"),
            (true, None) => format!("{{{lo},}}"),
            (true, Some(hi)) => format!("{{{lo},{hi}}}"),
        }))
    }

    /// A group starting at `(`. Returns false for groups that match nothing
    /// (comments and flags).
    fn group(&mut self, depth: usize) -> Res<bool> {
        self.i += 1;
        let saved = self.flags;
        match (self.peek(), self.peek_at(1)) {
            (Some('?'), next) => {
                self.i += 1;
                match next {
                    Some(':') => {
                        self.i += 1;
                        self.out.push_str("(?:");
                    }
                    Some('P') if self.peek_at(1) == Some('<') => {
                        self.i += 2;
                        let name = self.group_name('>')?;
                        self.groups += 1;
                        self.out.push_str(&format!("(?P<{name}>"));
                    }
                    Some('<') if !matches!(self.peek_at(1), Some('=' | '!')) => {
                        self.i += 1;
                        let name = self.group_name('>')?;
                        self.groups += 1;
                        self.out.push_str(&format!("(?P<{name}>"));
                    }
                    Some('#') => {
                        while self.peek().is_some_and(|c| c != ')') {
                            self.i += 1;
                        }
                        if self.peek().is_none() {
                            return error("missing )", self.i);
                        }
                        self.i += 1;
                        return Ok(false);
                    }
                    Some('=' | '!' | '<') => return Err(unsupported("look-around")),
                    Some('P') => return Err(unsupported("backreference")),
                    Some('>') => return Err(unsupported("atomic group")),
                    Some('|') => return Err(unsupported("branch reset")),
                    Some('(') => return Err(unsupported("conditional")),
                    Some(c) if "aiLmsux-".contains(c) => {
                        let mut on = true;
                        let mut flags = self.flags;
                        while let Some(c) = self.peek() {
                            let flag = match c {
                                'i' => Some(&mut flags.i),
                                'm' => Some(&mut flags.m),
                                's' => Some(&mut flags.s),
                                'x' => Some(&mut flags.x),
                                'a' => Some(&mut flags.a),
                                'L' | 'u' => None,
                                '-' if on => {
                                    on = false;
                                    self.i += 1;
                                    continue;
                                }
                                _ => break,
                            };
                            if let Some(flag) = flag {
                                *flag = on;
                            }
                            self.i += 1;
                        }
                        match self.peek() {
                            Some(')') => {
                                // global flags
                                self.i += 1;
                                self.global.i |= flags.i;
                                self.global.m |= flags.m;
                                self.global.s |= flags.s;
                                self.global.x |= flags.x;
                                self.global.a |= flags.a;
                                self.flags.x |= flags.x;
                                return Ok(false);
                            }
                            Some(':') => {
                                self.i += 1;
                                let named = [(flags.i, 'i'), (flags.m, 'm'), (flags.s, 's')];
                                let on: String =
                                    named.iter().filter(|f| f.0).map(|f| f.1).collect();
                                let off: String =
                                    named.iter().filter(|f| !f.0).map(|f| f.1).collect();
                                self.out.push_str("(?");
                                self.out.push_str(&on);
                                if !off.is_empty() {
                                    self.out.push('-');
                                    self.out.push_str(&off);
                                }
                                self.out.push(':');
                                self.flags = flags;
                            }
                            _ => return error("unknown extension", self.i),
                        }
                    }
                    _ => return error("unknown extension", self.i),
                }
            }
            (Some('*'), _) => return error("unknown verb", self.i + 1),
            _ => {
                self.groups += 1;
                self.out.push('(');
            }
        }
        self.alternation(depth + 1)?;
        if self.peek() != Some(')') {
            return error("missing )", self.i);
        }
        self.i += 1;
        self.out.push(')');
        self.flags = saved;
        Ok(true)
    }

    fn group_name(&mut self, end: char) -> Res<String> {
        let start = self.i;
        while self.peek().is_some_and(|c| c != end) {
            self.i += 1;
        }
        let name: String = self.p[start..self.i].iter().collect();
        if self.peek().is_none() {
            return if name.is_empty() {
                error("missing group name", self.i)
            } else {
                error(&format!("missing {end}"), self.i)
            };
        }
        if name.is_empty() {
            return error("missing group name", self.i);
        }
        let mut chars = name.chars();
        let first = chars.next().unwrap();
        if !(first == '_' || first.is_alphabetic())
            || !chars.all(|c| c == '_' || c.is_alphanumeric())
        {
            return error("bad character in group name", self.i);
        }
        self.i += 1;
        Ok(name)
    }

    /// An escape outside a class.
    fn escape(&mut self) -> Res<()> {
        let start = self.i;
        self.i += 1;
        let Some(c) = self.peek() else {
            return error("bad escape (end of pattern)", self.i);
        };
        self.i += 1;
        match c {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' if self.flags.a => {
                self.out.push_str(&ascii_class(c));
            }
            'b' if self.flags.a => self.out.push_str("(?-u:\\b)"),
            'm' if self.flags.a => self.out.push_str("(?-u:\\b{start})"),
            'M' if self.flags.a => self.out.push_str("(?-u:\\b{end})"),
            // (between two bytes of a character, to the Rust engine)
            'B' if self.flags.a => return Err(unsupported("\\B with the ASCII flag")),
            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'b' | 'B' | 'A' | 'n' | 't' | 'r' | 'f' | 'v'
            | 'a' => {
                self.out.push('\\');
                self.out.push(c);
            }
            'Z' | 'z' => self.out.push_str("\\z"),
            'm' => self.out.push_str("\\b{start}"),
            'M' => self.out.push_str("\\b{end}"),
            'p' | 'P' => self.property(c)?,
            'x' | 'u' | 'U' => {
                let ch = self.hex_escape(c, start)?;
                literal(ch, &mut self.out);
            }
            '0'..='9' => {
                if let Some(ch) = self.octal_escape(c, false) {
                    literal(ch, &mut self.out);
                } else {
                    let mut n = c.to_digit(10).unwrap() as usize;
                    if let Some(d) = self.peek().and_then(|d| d.to_digit(10)) {
                        self.i += 1;
                        n = n * 10 + d as usize;
                    }
                    if n > self.groups {
                        return error("invalid group reference", self.i);
                    }
                    return Err(unsupported("backreference"));
                }
            }
            'G' | 'K' | 'N' | 'X' => return Err(unsupported(&format!("\\{c}"))),
            c if c.is_ascii_alphabetic() => return error(&format!("bad escape \\{c}"), self.i),
            c => literal(c, &mut self.out),
        }
        Ok(())
    }

    fn property(&mut self, c: char) -> Res<()> {
        self.out.push('\\');
        self.out.push(c);
        if self.peek() == Some('{') {
            while let Some(d) = self.peek() {
                self.i += 1;
                self.out.push(d);
                if d == '}' {
                    break;
                }
            }
        } else if let Some(d) = self.peek() {
            self.i += 1;
            self.out.push(d);
        }
        Ok(())
    }

    /// `\xhh`, `\uhhhh` or `\Uhhhhhhhh`, after the letter.
    fn hex_escape(&mut self, c: char, start: usize) -> Res<char> {
        let n = match c {
            'x' => 2,
            'u' => 4,
            _ => 8,
        };
        let digits: String = self.p[self.i..]
            .iter()
            .take(n)
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if digits.len() < n {
            return error(&format!("incomplete escape \\{c}{digits}"), start + 2);
        }
        self.i += n;
        let value = u32::from_str_radix(&digits, 16).unwrap();
        char::from_u32(value).ok_or_else(|| format!("bad escape \\{c}{digits} at position {start}"))
    }

    /// An octal escape whose first digit `c` was just read: `\0`, `\0o`, `\0oo`,
    /// or (outside `\0`) three octal digits. `None` for a group reference.
    fn octal_escape(&mut self, c: char, in_class: bool) -> Option<char> {
        let octal = |c: Option<char>| c.filter(|c| ('0'..='7').contains(c));
        if c == '0' {
            let mut value = 0;
            for _ in 0..2 {
                match octal(self.peek()) {
                    Some(d) => {
                        value = value * 8 + d.to_digit(8).unwrap();
                        self.i += 1;
                    }
                    None => break,
                }
            }
            return char::from_u32(value);
        }
        if let (Some(d1), Some(d2)) = (octal(self.peek()), octal(self.peek_at(1)))
            && ('0'..='7').contains(&c)
        {
            let value = c.to_digit(8)? * 64 + d1.to_digit(8)? * 8 + d2.to_digit(8)?;
            self.i += 2;
            return char::from_u32(value);
        }
        if in_class && ('1'..='7').contains(&c) {
            let mut value = c.to_digit(8)?;
            if let Some(d) = octal(self.peek()) {
                value = value * 8 + d.to_digit(8)?;
                self.i += 1;
            }
            return char::from_u32(value);
        }
        None
    }

    /// A character class, starting at `[`.
    fn class(&mut self) -> Res<()> {
        self.i += 1;
        self.out.push('[');
        if self.peek() == Some('^') {
            self.i += 1;
            self.out.push('^');
        }
        let mut first = true;
        loop {
            let Some(c) = self.peek() else {
                return error("unterminated character set", self.i);
            };
            if c == ']' && !first {
                self.i += 1;
                self.out.push(']');
                return Ok(());
            }
            first = false;
            // a POSIX class like [:alpha:]
            if c == '[' && self.peek_at(1) == Some(':') {
                let rest: String = self.p[self.i..].iter().take(20).collect();
                if let Some(end) = rest[2..].find(":]") {
                    let name = &rest[2..2 + end];
                    let bare = name.strip_prefix('^').unwrap_or(name);
                    if !bare.is_empty() && bare.chars().all(|c| c.is_ascii_alphabetic()) {
                        self.i += name.chars().count() + 4;
                        match posix_class(bare) {
                            None => return error("unknown property", self.i),
                            // (the engine's own are ASCII only)
                            Some(_) if self.flags.a => self.out.push_str(&format!("[:{name}:]")),
                            Some(members) if bare == name => {
                                self.out.push_str(&format!("[{members}]"));
                            }
                            Some(members) => self.out.push_str(&format!("[^[{members}]]")),
                        }
                        continue;
                    }
                }
            }
            let start = self.i;
            let lo = self.class_atom()?;
            // a range
            if self.peek() == Some('-') && self.peek_at(1).is_some_and(|c| c != ']') {
                self.i += 1;
                let hi = self.class_atom()?;
                match (lo, hi) {
                    (ClassAtom::Char(lo), ClassAtom::Char(hi)) => {
                        if lo > hi {
                            return error("bad character range", self.i);
                        }
                        literal(lo, &mut self.out);
                        self.out.push('-');
                        literal(hi, &mut self.out);
                    }
                    _ => {
                        let text: String = self.p[start..self.i].iter().collect();
                        return error(&format!("bad character range {text}"), start);
                    }
                }
                continue;
            }
            match lo {
                ClassAtom::Char(c) => literal(c, &mut self.out),
                ClassAtom::Set(s) => self.out.push_str(&s),
            }
        }
    }

    fn class_atom(&mut self) -> Res<ClassAtom> {
        let c = self.peek().unwrap();
        self.i += 1;
        if c != '\\' {
            return Ok(ClassAtom::Char(c));
        }
        let start = self.i - 1;
        let Some(e) = self.peek() else {
            return error("unterminated character set", self.i);
        };
        self.i += 1;
        Ok(match e {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' if self.flags.a => ClassAtom::Set(ascii_class(e)),
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => ClassAtom::Set(format!("\\{e}")),
            'p' | 'P' => {
                let saved = std::mem::take(&mut self.out);
                self.property(e)?;
                ClassAtom::Set(std::mem::replace(&mut self.out, saved))
            }
            'n' => ClassAtom::Char('\n'),
            't' => ClassAtom::Char('\t'),
            'r' => ClassAtom::Char('\r'),
            'f' => ClassAtom::Char('\x0c'),
            'v' => ClassAtom::Char('\x0b'),
            'a' => ClassAtom::Char('\x07'),
            'b' => ClassAtom::Char('\x08'),
            'x' | 'u' | 'U' => ClassAtom::Char(self.hex_escape(e, start)?),
            '0'..='7' => match self.octal_escape(e, true) {
                Some(c) => ClassAtom::Char(c),
                None => return error(&format!("bad escape \\{e}"), self.i),
            },
            e if e.is_ascii_alphanumeric() => return error(&format!("bad escape \\{e}"), self.i),
            e => ClassAtom::Char(e),
        })
    }
}

enum ClassAtom {
    Char(char),
    /// A class escape such as `\d`, already translated.
    Set(String),
}

/// A replacement template, as Python's `regex` module parses it.
struct Template {
    parts: Vec<Part>,
}

enum Part {
    Text(String),
    Group(usize),
}

impl Template {
    fn parse(repl: &str, re: &PikeVM) -> Result<Template, String> {
        let info = re.get_nfa().group_info();
        let pid = regex_automata::PatternID::ZERO;
        let p: Vec<char> = repl.chars().collect();
        let mut parts = Vec::new();
        let mut text = String::new();
        let mut i = 0;
        while i < p.len() {
            let c = p[i];
            i += 1;
            if c != '\\' {
                text.push(c);
                continue;
            }
            let Some(&e) = p.get(i) else {
                return error("bad escape (end of pattern)", i);
            };
            i += 1;
            let mut group = None;
            match e {
                'n' => text.push('\n'),
                't' => text.push('\t'),
                'r' => text.push('\r'),
                'f' => text.push('\x0c'),
                'v' => text.push('\x0b'),
                'a' => text.push('\x07'),
                'b' => text.push('\x08'),
                '\\' => text.push('\\'),
                'g' => {
                    if p.get(i) != Some(&'<') {
                        return error("missing <", i);
                    }
                    i += 1;
                    let start = i;
                    while i < p.len() && p[i] != '>' {
                        i += 1;
                    }
                    let name: String = p[start..i].iter().collect();
                    if i >= p.len() {
                        return if name.is_empty() {
                            error("missing group name", i)
                        } else {
                            error("missing >", i)
                        };
                    }
                    i += 1;
                    if name.is_empty() {
                        return error("missing group name", i - 1);
                    }
                    if name.chars().all(|c| c.is_ascii_digit()) {
                        group = Some(name.parse::<usize>().unwrap_or(usize::MAX));
                    } else {
                        let mut chars = name.chars();
                        let first = chars.next().unwrap();
                        if !(first == '_' || first.is_alphabetic())
                            || !chars.all(|c| c == '_' || c.is_alphanumeric())
                        {
                            return error("bad character in group name", i);
                        }
                        match info.to_index(pid, &name) {
                            Some(n) => group = Some(n),
                            // an IndexError
                            None => return Err("unknown group".into()),
                        }
                    }
                }
                '0'..='9' => {
                    let octal = |c: Option<&char>| c.filter(|c| ('0'..='7').contains(*c)).copied();
                    if e == '0' {
                        let mut value = 0;
                        for _ in 0..2 {
                            match octal(p.get(i)) {
                                Some(d) => {
                                    value = value * 8 + d.to_digit(8).unwrap();
                                    i += 1;
                                }
                                None => break,
                            }
                        }
                        text.push(char::from_u32(value).unwrap());
                    } else if let (true, Some(d1), Some(d2)) = (
                        ('0'..='7').contains(&e),
                        octal(p.get(i)),
                        octal(p.get(i + 1)),
                    ) {
                        let value = e.to_digit(8).unwrap() * 64
                            + d1.to_digit(8).unwrap() * 8
                            + d2.to_digit(8).unwrap();
                        i += 2;
                        text.push(char::from_u32(value).unwrap_or('\u{fffd}'));
                    } else {
                        let mut n = e.to_digit(10).unwrap() as usize;
                        if let Some(d) = p.get(i).and_then(|d| d.to_digit(10)) {
                            n = n * 10 + d as usize;
                            i += 1;
                        }
                        group = Some(n);
                    }
                }
                e if e.is_ascii_alphabetic() => return error(&format!("bad escape \\{e}"), i),
                e => {
                    text.push('\\');
                    text.push(e);
                }
            }
            if let Some(n) = group {
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                parts.push(Part::Group(n));
            }
        }
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }
        Ok(Template { parts })
    }

    fn expand(
        &self,
        input: &str,
        caps: &regex_automata::util::captures::Captures,
        out: &mut String,
    ) -> Result<(), String> {
        for part in &self.parts {
            match part {
                Part::Text(t) => out.push_str(t),
                Part::Group(n) => {
                    if *n >= caps.group_len() {
                        return Err("invalid group reference".into());
                    }
                    if let Some(span) = caps.get_group(*n) {
                        out.push_str(&input[span.start..span.end]);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(input: &str, pattern: &str, repl: &str) -> String {
        sub(input, pattern, repl).unwrap_or_else(|e| format!("!! {e}"))
    }

    /// As the `regex` module has them (checked against regex 2026.11.18):
    /// Unicode, but for the digits.
    #[test]
    fn posix_classes() {
        let text = "a\u{e9}1\u{663}_ x";
        assert_eq!(s(text, "[[:alpha:]]", "X"), "XX1\u{663}_ X");
        assert_eq!(s(text, "[[:alnum:]]", "X"), "XXX\u{663}_ X");
        assert_eq!(s(text, "[[:digit:]]", "X"), "a\u{e9}X\u{663}_ x");
        assert_eq!(s(text, "[[:word:]]", "X"), "XXXXX X");
        assert_eq!(s(text, "[[:^alpha:]]", "X"), "a\u{e9}XXXXx");
        assert_eq!(s(text, "[^[:alpha:]]", "X"), "a\u{e9}XXXXx");
        assert_eq!(s(text, "[[:alpha:][:digit:]_]+", "X"), "X\u{663}X X");
        assert_eq!(s(text, "[[:punct:]\u{e9}]", "X"), "aX1\u{663}X x");
        assert_eq!(s("a\u{c9}\u{df}", "[[:upper:]]", "X"), "aX\u{df}");
        assert_eq!(s("a\u{c9}\u{df}", "[[:lower:]]", "X"), "X\u{c9}X");
        assert_eq!(s("a b\u{a0}c\u{2003}d", "[[:space:]]", "X"), "aXbXcXd");
        assert_eq!(s("a b\u{a0}\tc\nd", "[[:blank:]]", "X"), "aXbXXc\nd");
        assert_eq!(s("a.b\u{20ac}c\u{bf}d'e", "[[:punct:]]", "X"), "aXbXcXdXe");
        assert_eq!(
            s("a \u{a0}\u{7}\u{e9}", "[[:graph:]]", "X"),
            "X \u{a0}\u{7}X"
        );
        assert_eq!(s("a \u{a0}\u{7}\u{e9}", "[[:print:]]", "X"), "XXX\u{7}X");
        assert_eq!(s("a\u{7}\u{85}", "[[:cntrl:]]", "X"), "aXX");
        assert_eq!(s("aFg\u{663}f", "[[:xdigit:]]", "X"), "XXg\u{663}X");
        assert_eq!(
            s(text, "[[:nosuch:]]", "X"),
            "!! unknown property at position 11"
        );
    }

    /// `(?a)`: ASCII only, for the whole pattern wherever it's written.
    #[test]
    fn ascii_flag() {
        let text = "a\u{e9}1\u{663}_ x";
        assert_eq!(s(text, "(?a)[[:alpha:]]", "X"), "X\u{e9}1\u{663}_ X");
        assert_eq!(s(text, "(?a)\\w", "X"), "X\u{e9}X\u{663}X X");
        assert_eq!(s(text, "\\w(?a)", "X"), "X\u{e9}X\u{663}X X");
        assert_eq!(s(text, "(?a)\\W", "X"), "aX1X_Xx");
        assert_eq!(s(text, "(?a)\\d", "X"), "a\u{e9}X\u{663}_ x");
        assert_eq!(s(text, "(?a)\\D", "X"), "XX1XXXX");
        assert_eq!(s("a b\u{a0}c", "(?a)\\s", "X"), "aXb\u{a0}c");
        assert_eq!(s("a b\u{a0}c", "(?a)\\S", "X"), "X XXX");
        assert_eq!(s(text, "(?a)[\\w ]", "X"), "X\u{e9}X\u{663}XXX");
        assert_eq!(s(text, "(?a)[^\\d\\s]", "X"), "XX1XX X");
        assert_eq!(s("a\u{e9} x", "(?a)\\b", "|"), "|a|\u{e9} |x|");
        // for a group only
        assert_eq!(s(text, "(?a:\\w)|\\d", "X"), "X\u{e9}XXX X");
        assert_eq!(
            s(text, "(?a)\\B", "X"),
            "!! unsupported regular expression: \\B with the ASCII flag"
        );
    }

    #[test]
    fn leftmost_longest() {
        assert_eq!(s("abab", "a|ab", "X"), "XX");
        assert_eq!(s("aaa", "a*?", "X"), "XX");
        assert_eq!(s("aaa", "a*", "X"), "XX");
        assert_eq!(s("abc", "", "-"), "-a-b-c-");
        assert_eq!(s("abc", "x*|b", "-"), "-a--c-");
        assert_eq!(s("abcd", "a|ab|abc", "[\\g<0>]"), "[abc]d");
        assert_eq!(s("abcd", "(ab|a)(bcd|cd)?", "[\\1,\\2]"), "[ab,cd]");
        assert_eq!(s("abcd", "(a|ab)(c|bcd)(d*)", "[\\1,\\2,\\3]"), "[a,bcd,]");
        assert_eq!(s("ab", "(a|b)*", "[\\1]"), "[b][]");
        assert_eq!(s("café", "é", "E"), "cafE");
        assert_eq!(s("é", "", "-"), "-é-");
    }

    #[test]
    fn anchors() {
        assert_eq!(s("a\n", "$", "X"), "aX\nX");
        assert_eq!(s("ab", "$", "X"), "abX");
        assert_eq!(s("a\n", "\\Z", "X"), "a\nX");
        assert_eq!(s("a\nb", "a(?m)$", "X"), "X\nb");
        assert_eq!(s("x.bam", "\\.bam$", ""), "x");
    }

    #[test]
    fn syntax() {
        assert_eq!(s("a12b", "[[:digit:]]+", "X"), "aXb");
        assert_eq!(s("ab", "(?x) a b # comment", "X"), "X");
        assert_eq!(s("A", "\\101", "x"), "x");
        assert_eq!(s("A", "[\\101]", "x"), "x");
        assert_eq!(s("abc", "[]a]", "X"), "Xbc");
        assert_eq!(s("abc", "[^]a]", "X"), "aXX");
        assert_eq!(s("a-c", "[a-]", "X"), "XXc");
        assert_eq!(s("a{b", "a{", "X"), "Xb");
        assert_eq!(s("aaa", "a{,2}", "X"), "XXX");
        assert_eq!(s("é", "(?i)É", "X"), "X");
        assert_eq!(s("x&y", "[&]", "+"), "x+y");
    }

    #[test]
    fn errors() {
        assert_eq!(s("abc", "(ab", "X"), "!! missing ) at position 3");
        assert_eq!(
            s("abc", "ab)", "X"),
            "!! unbalanced parenthesis at position 2"
        );
        assert_eq!(s("abc", "*a", "X"), "!! nothing to repeat at position 0");
        assert_eq!(s("abc", "a**", "X"), "!! multiple repeat at position 2");
        assert_eq!(
            s("abc", "[a", "X"),
            "!! unterminated character set at position 2"
        );
        assert_eq!(
            s("abc", "a{2,1}", "X"),
            "!! min repeat greater than max repeat at position 2"
        );
        assert_eq!(s("abc", "\\q", "X"), "!! bad escape \\q at position 2");
        assert_eq!(
            s("abc", "a\\", "X"),
            "!! bad escape (end of pattern) at position 2"
        );
        assert_eq!(
            s("abc", "\\1", "X"),
            "!! invalid group reference at position 2"
        );
        assert_eq!(
            s("abc", "\\x4", "X"),
            "!! incomplete escape \\x4 at position 2"
        );
        assert_eq!(s("abc", "(b)", "\\q"), "!! bad escape \\q at position 2");
        assert_eq!(s("abc", "(b)", "\\3"), "!! invalid group reference");
        assert_eq!(s("xyz", "(b)", "\\3"), "xyz");
        assert_eq!(s("xyz", "(b)", "\\g<x>"), "!! unknown group");
        assert_eq!(s("abc", "(b)", "\\n\\.\\0"), "a\n\\.\0c");
        assert_eq!(s("abc", "(?P<x>b)|(c)", "[\\g<x>\\2]"), "a[b][c]");
    }
}
