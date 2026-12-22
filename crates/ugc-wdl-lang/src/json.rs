//! JSON as Python's `json` module reads and writes it, which is what miniwdl uses
//! for inputs, outputs, `read_json()` and `write_json()`: object keys keep their
//! order, `NaN` and `Infinity` are accepted and written, non-ASCII characters are
//! escaped, and errors carry Python's messages and positions.

use std::collections::HashMap;

use crate::py;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// Python's integers are unbounded; ours are 64-bit.
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    /// Members in order, without duplicate keys.
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Python's `json.dumps(value)`, or with `indent`, `json.dumps(value, indent=n)`.
    pub fn dumps(&self, indent: Option<usize>) -> String {
        let mut out = String::new();
        let sep = if indent.is_some() { "," } else { ", " };
        self.write(&mut out, indent, 0, (sep, ": "));
        out
    }

    /// `json.dumps(value, separators=(",", ":"))`
    pub fn dumps_compact(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, None, 0, (",", ":"));
        out
    }

    fn write(&self, out: &mut String, indent: Option<usize>, depth: usize, seps: (&str, &str)) {
        let newline = |out: &mut String, depth: usize| {
            if let Some(n) = indent {
                out.push('\n');
                out.push_str(&" ".repeat(n * depth));
            }
        };
        let (sep, key_sep) = seps;
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => out.push_str(&i.to_string()),
            Json::Float(x) => out.push_str(&float(*x)),
            Json::Str(s) => py::json_string(s, out),
            Json::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(sep);
                    }
                    newline(out, depth + 1);
                    item.write(out, indent, depth + 1, seps);
                }
                newline(out, depth);
                out.push(']');
            }
            Json::Object(members) => {
                if members.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (k, v)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push_str(sep);
                    }
                    newline(out, depth + 1);
                    py::json_string(k, out);
                    out.push_str(key_sep);
                    v.write(out, indent, depth + 1, seps);
                }
                newline(out, depth);
                out.push('}');
            }
        }
    }

    /// Python's `json.loads`, with its error message on failure.
    pub fn loads(text: &str) -> Result<Json, String> {
        let chars: Vec<char> = text.chars().collect();
        let p = Parser {
            s: &chars,
            depth: std::cell::Cell::new(0),
        };
        if chars.first() == Some(&'\u{feff}') {
            return Err(p.error("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0));
        }
        let start = p.ws(0);
        let (value, end) = match p.value(start) {
            Ok(v) => v,
            Err(Fail::Stop(i)) => return Err(p.error("Expecting value", i)),
            Err(Fail::Error(e)) => return Err(e),
        };
        let end = p.ws(end);
        if end != chars.len() {
            return Err(p.error("Extra data", end));
        }
        Ok(value)
    }
}

/// A float as Python's `json.dumps` writes it.
fn float(x: f64) -> String {
    if x.is_nan() {
        "NaN".into()
    } else if x.is_infinite() {
        if x > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        py::float_repr(x)
    }
}

/// Ways Python's scanner fails: `StopIteration` (no value at this position, which
/// callers report as "Expecting value") or a decoding error.
enum Fail {
    Stop(usize),
    Error(String),
}

struct Parser<'a> {
    s: &'a [char],
    /// How many arrays and objects the value being read is inside.
    depth: std::cell::Cell<usize>,
}

/// The number of members from which an object's keys are looked up in a table.
const INDEXED_FROM: usize = 32;

/// How deep arrays and objects may nest. Reading them recurses, as Python's
/// decoder does, which stops with a RecursionError when its stack runs out.
const MAX_DEPTH: usize = 10_000;

type Scan<T> = Result<(T, usize), Fail>;

impl Parser<'_> {
    /// A `JSONDecodeError` message at character index `pos`.
    fn error(&self, msg: &str, pos: usize) -> String {
        let before = &self.s[..pos.min(self.s.len())];
        let line = before.iter().filter(|&&c| c == '\n').count() + 1;
        let col = match before.iter().rposition(|&c| c == '\n') {
            Some(nl) => pos - nl,
            None => pos + 1,
        };
        format!("{msg}: line {line} column {col} (char {pos})")
    }

    fn fail<T>(&self, msg: &str, pos: usize) -> Scan<T> {
        Err(Fail::Error(self.error(msg, pos)))
    }

    fn ws(&self, mut i: usize) -> usize {
        while i < self.s.len() && matches!(self.s[i], ' ' | '\t' | '\n' | '\r') {
            i += 1;
        }
        i
    }

    fn starts(&self, i: usize, word: &str) -> bool {
        let w: Vec<char> = word.chars().collect();
        self.s.len() >= i + w.len() && self.s[i..i + w.len()] == w[..]
    }

    fn value(&self, i: usize) -> Scan<Json> {
        let Some(&c) = self.s.get(i) else {
            return Err(Fail::Stop(i));
        };
        match c {
            '"' => {
                let (s, end) = self.string(i + 1)?;
                Ok((Json::Str(s), end))
            }
            '{' | '[' => {
                let kind = if c == '{' { "object" } else { "array" };
                self.depth.set(self.depth.get() + 1);
                if self.depth.get() > MAX_DEPTH {
                    return Err(Fail::Error(format!(
                        "maximum recursion depth exceeded while decoding a JSON {kind} from a \
                         unicode string"
                    )));
                }
                let read = if c == '{' {
                    self.object(i + 1)
                } else {
                    self.array(i + 1)
                };
                self.depth.set(self.depth.get() - 1);
                read
            }
            'n' if self.starts(i, "null") => Ok((Json::Null, i + 4)),
            't' if self.starts(i, "true") => Ok((Json::Bool(true), i + 4)),
            'f' if self.starts(i, "false") => Ok((Json::Bool(false), i + 5)),
            'N' if self.starts(i, "NaN") => Ok((Json::Float(f64::NAN), i + 3)),
            'I' if self.starts(i, "Infinity") => Ok((Json::Float(f64::INFINITY), i + 8)),
            '-' if self.starts(i, "-Infinity") => Ok((Json::Float(f64::NEG_INFINITY), i + 9)),
            _ => self.number(i),
        }
    }

    fn number(&self, start: usize) -> Scan<Json> {
        let s = self.s;
        let digit = |i: usize| s.get(i).is_some_and(|c| c.is_ascii_digit());
        let mut i = start;
        if s.get(i) == Some(&'-') {
            i += 1;
        }
        match s.get(i) {
            Some('0') => i += 1,
            Some('1'..='9') => {
                while digit(i) {
                    i += 1;
                }
            }
            _ => return Err(Fail::Stop(start)),
        }
        let mut is_float = false;
        if s.get(i) == Some(&'.') && digit(i + 1) {
            i += 1;
            while digit(i) {
                i += 1;
            }
            is_float = true;
        }
        if matches!(s.get(i), Some('e' | 'E')) {
            let mut j = i + 1;
            if matches!(s.get(j), Some('+' | '-')) {
                j += 1;
            }
            if digit(j) {
                while digit(j) {
                    j += 1;
                }
                i = j;
                is_float = true;
            }
        }
        let text: String = s[start..i].iter().collect();
        if is_float {
            Ok((Json::Float(text.parse().unwrap()), i))
        } else {
            match text.parse() {
                Ok(n) => Ok((Json::Int(n), i)),
                Err(_) => Err(Fail::Error(py::INT_OVERFLOW.into())),
            }
        }
    }

    /// The string whose opening quote is just before `start`.
    fn string(&self, start: usize) -> Scan<String> {
        let s = self.s;
        let begin = start - 1;
        let mut out = String::new();
        let mut i = start;
        loop {
            let Some(&c) = s.get(i) else {
                return self.fail("Unterminated string starting at", begin);
            };
            match c {
                '"' => return Ok((out, i + 1)),
                '\\' => {}
                c if (c as u32) <= 0x1f => return self.fail("Invalid control character at", i),
                c => {
                    out.push(c);
                    i += 1;
                    continue;
                }
            }
            i += 1;
            let Some(&e) = s.get(i) else {
                return self.fail("Unterminated string starting at", begin);
            };
            if e != 'u' {
                let decoded = match e {
                    '"' => '"',
                    '\\' => '\\',
                    '/' => '/',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    _ => return self.fail("Invalid \\escape", i - 1),
                };
                out.push(decoded);
                i += 1;
                continue;
            }
            i += 1;
            let end = i + 4;
            if end >= s.len() {
                return self.fail("Invalid \\uXXXX escape", i - 1);
            }
            let Some(mut c) = hex4(&s[i..end]) else {
                return self.fail("Invalid \\uXXXX escape", end - 5);
            };
            i = end;
            if (0xd800..0xdc00).contains(&c)
                && end + 6 < s.len()
                && s[end] == '\\'
                && s[end + 1] == 'u'
            {
                let Some(c2) = hex4(&s[end + 2..end + 6]) else {
                    return self.fail("Invalid \\uXXXX escape", end + 1);
                };
                if (0xdc00..0xe000).contains(&c2) {
                    c = 0x10000 + ((c - 0xd800) << 10) + (c2 - 0xdc00);
                    i = end + 6;
                }
            }
            // a lone surrogate, which Python can hold in a string and we can't
            let Some(c) = char::from_u32(c) else {
                return self.fail(
                    &format!("lone surrogate \\u{c:04x} isn't supported"),
                    end - 6,
                );
            };
            out.push(c);
        }
    }

    fn object(&self, start: usize) -> Scan<Json> {
        let s = self.s;
        let mut members: Vec<(String, Json)> = Vec::new();
        // where each key is, once there are enough of them that looking
        // through them all for every new one would show
        let mut index: Option<HashMap<String, usize>> = None;
        let mut i = self.ws(start);
        if s.get(i) == Some(&'}') {
            return Ok((Json::Object(members), i + 1));
        }
        loop {
            if s.get(i) != Some(&'"') {
                return self.fail("Expecting property name enclosed in double quotes", i);
            }
            let (key, next) = self.string(i + 1)?;
            i = self.ws(next);
            if s.get(i) != Some(&':') {
                return self.fail("Expecting ':' delimiter", i);
            }
            i = self.ws(i + 1);
            let (value, next) = self.value(i)?;
            // a repeated key keeps its first position and takes the last value
            let at = match &index {
                Some(index) => index.get(&key).copied(),
                None => members.iter().position(|(k, _)| *k == key),
            };
            match at {
                Some(at) => members[at].1 = value,
                None => {
                    if let Some(index) = &mut index {
                        index.insert(key.clone(), members.len());
                    }
                    members.push((key, value));
                    if index.is_none() && members.len() == INDEXED_FROM {
                        index = Some(
                            members
                                .iter()
                                .enumerate()
                                .map(|(at, (k, _))| (k.clone(), at))
                                .collect(),
                        );
                    }
                }
            }
            i = self.ws(next);
            if s.get(i) == Some(&'}') {
                return Ok((Json::Object(members), i + 1));
            }
            if s.get(i) != Some(&',') {
                return self.fail("Expecting ',' delimiter", i);
            }
            i = self.ws(i + 1);
        }
    }

    fn array(&self, start: usize) -> Scan<Json> {
        let s = self.s;
        let mut items = Vec::new();
        let mut i = self.ws(start);
        if s.get(i) == Some(&']') {
            return Ok((Json::Array(items), i + 1));
        }
        loop {
            let (value, next) = self.value(i)?;
            items.push(value);
            i = self.ws(next);
            if s.get(i) == Some(&']') {
                return Ok((Json::Array(items), i + 1));
            }
            if s.get(i) != Some(&',') {
                return self.fail("Expecting ',' delimiter", i);
            }
            i = self.ws(i + 1);
        }
    }
}

fn hex4(cs: &[char]) -> Option<u32> {
    cs.iter()
        .try_fold(0u32, |acc, c| Some(acc * 16 + c.to_digit(16)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repeated key keeps its first position and takes the last value,
    /// however many keys there are (they're looked up differently from 32).
    #[test]
    fn repeated_keys() {
        for n in [3, 31, 32, 33, 500] {
            let mut text = String::from("{");
            for i in 0..n {
                text.push_str(&format!("\"k{i}\": {i}, "));
            }
            // the first key, one in the middle and the last, again
            text.push_str(&format!(
                "\"k0\": -1, \"k{}\": -2, \"new\": 0, \"k{}\": -3, \"new\": 1}}",
                n / 2,
                n - 1
            ));
            let Ok(Json::Object(members)) = Json::loads(&text) else {
                panic!("{text}");
            };
            let keys: Vec<&str> = members.iter().map(|(k, _)| k.as_str()).collect();
            let mut wanted: Vec<String> = (0..n).map(|i| format!("k{i}")).collect();
            wanted.push("new".into());
            assert_eq!(keys, wanted);
            let value = |k: &str| members.iter().find(|(n, _)| n == k).unwrap().1.clone();
            assert_eq!(value("k0"), Json::Int(-1));
            assert_eq!(value(&format!("k{}", n / 2)), Json::Int(-2));
            assert_eq!(value(&format!("k{}", n - 1)), Json::Int(-3));
            assert_eq!(value("new"), Json::Int(1));
            if n > 3 {
                assert_eq!(value("k1"), Json::Int(1));
            }
        }
    }

    #[test]
    fn nesting() {
        // (on a stack as large as the one ugc-wdl runs with)
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(|| {
                let nested = |open: &str, close: &str, n: usize| open.repeat(n) + &close.repeat(n);
                assert!(Json::loads(&nested("[", "]", 10_000)).is_ok());
                assert!(Json::loads(&nested("{\"a\":[", "]}", 5_000)).is_ok());
                assert_eq!(
            Json::loads(&nested("[", "]", 10_001)),
            Err(
                "maximum recursion depth exceeded while decoding a JSON array from a unicode \
                 string"
                    .to_string()
            )
        );
                // (the depth is of what's open, not of what has been read)
                assert!(Json::loads(&format!("[{}]", vec!["[[]]"; 20_000].join(","))).is_ok());
                // far deeper, and never closed
                assert_eq!(
            Json::loads(&"{\"a\":".repeat(3_000_000)),
            Err(
                "maximum recursion depth exceeded while decoding a JSON object from a unicode \
                 string"
                    .to_string()
            )
        );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn errors() {
        let cases = [
            ("", "Expecting value: line 1 column 1 (char 0)"),
            (" ", "Expecting value: line 1 column 2 (char 1)"),
            ("[1,]", "Expecting value: line 1 column 4 (char 3)"),
            (
                "{\"a\":1,}",
                "Expecting property name enclosed in double quotes: line 1 column 8 (char 7)",
            ),
            (
                "{",
                "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
            ),
            ("[", "Expecting value: line 1 column 2 (char 1)"),
            ("[1", "Expecting ',' delimiter: line 1 column 3 (char 2)"),
            // (not Python's: it holds a surrogate in a string, which we can't)
            (
                "[\"\\ud800\"]",
                "lone surrogate \\ud800 isn't supported: line 1 column 3 (char 2)",
            ),
            (
                "\"a\\ud83d\\u0041\"",
                "lone surrogate \\ud83d isn't supported: line 1 column 3 (char 2)",
            ),
            (
                "\"abc",
                "Unterminated string starting at: line 1 column 1 (char 0)",
            ),
            ("\"a\\x\"", "Invalid \\escape: line 1 column 3 (char 2)"),
            (
                "\"a\\u12\"",
                "Invalid \\uXXXX escape: line 1 column 4 (char 3)",
            ),
            (
                "\"a\u{1}\"",
                "Invalid control character at: line 1 column 3 (char 2)",
            ),
            ("1 2", "Extra data: line 1 column 3 (char 2)"),
            (
                "{\"a\" 1}",
                "Expecting ':' delimiter: line 1 column 6 (char 5)",
            ),
            ("-", "Expecting value: line 1 column 1 (char 0)"),
            ("01", "Extra data: line 1 column 2 (char 1)"),
            ("1.e5", "Extra data: line 1 column 2 (char 1)"),
            (
                "\u{feff}1",
                "Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)",
            ),
            ("[1]\n  x", "Extra data: line 2 column 3 (char 6)"),
            ("[1,\n2,\n@]", "Expecting value: line 3 column 1 (char 7)"),
        ];
        for (text, message) in cases {
            assert_eq!(Json::loads(text), Err(message.to_string()), "{text:?}");
        }
    }

    #[test]
    fn values() {
        assert_eq!(
            Json::loads("{\"a\":1,\"a\":2,\"b\":[true,null,-0,2.50]}"),
            Ok(Json::Object(vec![
                ("a".into(), Json::Int(2)),
                (
                    "b".into(),
                    Json::Array(vec![
                        Json::Bool(true),
                        Json::Null,
                        Json::Int(0),
                        Json::Float(2.5)
                    ])
                ),
            ]))
        );
        assert_eq!(
            Json::loads("\"\\ud83d\\ude00\""),
            Ok(Json::Str("\u{1F600}".into()))
        );
        assert_eq!(Json::loads("1E400"), Ok(Json::Float(f64::INFINITY)));
    }

    #[test]
    fn dumps() {
        let j = Json::loads("{\"a\":[1,2.5,{\"b\":null}],\"c\":\"\u{e9}\\n\",\"d\":[],\"e\":{}}")
            .unwrap();
        assert_eq!(
            j.dumps(Some(2)),
            "{\n  \"a\": [\n    1,\n    2.5,\n    {\n      \"b\": null\n    }\n  ],\n  \"c\": \"\\u00e9\\n\",\n  \"d\": [],\n  \"e\": {}\n}"
        );
        let j = Json::Array(vec![
            Json::Float(f64::INFINITY),
            Json::Float(f64::NAN),
            Json::Float(1e16),
            Json::Bool(true),
        ]);
        assert_eq!(j.dumps(None), "[Infinity, NaN, 1e+16, true]");
    }
}
