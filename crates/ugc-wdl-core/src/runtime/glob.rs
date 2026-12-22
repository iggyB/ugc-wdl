//! Python's `glob.glob(pattern)` (non-recursive), which task outputs' `glob()`
//! uses: `*`, `?` and `[...]` within path components, names starting with `.`
//! only matched by patterns that start with `.`, and results in directory
//! listing order.

use std::fs;
use std::path::PathBuf;

use super::fs::{is_dir, lexists};

fn has_magic(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// Python's `os.path.split`.
fn split(path: &str) -> (String, String) {
    match path.rfind('/') {
        Some(i) => {
            let head = &path[..=i];
            let tail = &path[i + 1..];
            let trimmed = head.trim_end_matches('/');
            let head = if trimmed.is_empty() { head } else { trimmed };
            (head.to_string(), tail.to_string())
        }
        None => (String::new(), path.to_string()),
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// A match whose name isn't UTF-8, so that it can't be among the paths: where
/// it is, and whether it's a directory the pattern goes on into.
pub type Unnamed = (PathBuf, bool);

/// The paths matching `pattern`.
pub fn glob(pattern: &str) -> Vec<String> {
    glob_noting(pattern, &mut Vec::new())
}

/// As [`glob`], adding to `unnamed` the matches it had to leave out.
pub fn glob_noting(pattern: &str, unnamed: &mut Vec<Unnamed>) -> Vec<String> {
    iglob(pattern, false, unnamed)
}

fn iglob(pathname: &str, dironly: bool, unnamed: &mut Vec<Unnamed>) -> Vec<String> {
    let (dirname, basename) = split(pathname);
    if !has_magic(pathname) {
        let found = if !basename.is_empty() {
            lexists(pathname)
        } else {
            is_dir(&dirname)
        };
        return if found {
            vec![pathname.to_string()]
        } else {
            vec![]
        };
    }
    if dirname.is_empty() {
        return glob1("", &basename, dironly, unnamed);
    }
    let dirs = if dirname != pathname && has_magic(&dirname) {
        iglob(&dirname, true, unnamed)
    } else {
        vec![dirname]
    };
    let mut out = Vec::new();
    for d in dirs {
        let names = if has_magic(&basename) {
            glob1(&d, &basename, dironly, unnamed)
        } else {
            glob0(&d, &basename)
        };
        for name in names {
            out.push(join(&d, &name));
        }
    }
    out
}

fn glob1(dirname: &str, pattern: &str, dironly: bool, unnamed: &mut Vec<Unnamed>) -> Vec<String> {
    let dir = if dirname.is_empty() { "." } else { dirname };
    let Ok(entries) = fs::read_dir(dir) else {
        return vec![];
    };
    let hidden_ok = pattern.starts_with('.');
    let matcher = Pattern::new(pattern);
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let utf8 = name.to_str();
        let name = name.to_string_lossy().into_owned();
        if dironly && !entry.path().is_dir() {
            continue;
        }
        if !hidden_ok && name.starts_with('.') {
            continue;
        }
        if matcher.matches(&name) {
            match utf8 {
                Some(_) => out.push(name),
                None => unnamed.push((entry.path(), dironly)),
            }
        }
    }
    out
}

fn glob0(dirname: &str, basename: &str) -> Vec<String> {
    if !basename.is_empty() {
        if lexists(&join(dirname, basename)) {
            return vec![basename.to_string()];
        }
    } else if is_dir(dirname) {
        return vec![String::new()];
    }
    vec![]
}

enum Token {
    Star,
    Any,
    Char(char),
    Class {
        negate: bool,
        items: Vec<(char, char)>,
    },
}

/// A compiled `fnmatch` pattern.
struct Pattern(Vec<Token>);

impl Pattern {
    /// Parse like `fnmatch.translate`.
    fn new(pat: &str) -> Pattern {
        let chars: Vec<char> = pat.chars().collect();
        let n = chars.len();
        let mut tokens = Vec::new();
        let mut i = 0;
        while i < n {
            let c = chars[i];
            i += 1;
            match c {
                '*' => {
                    if !matches!(tokens.last(), Some(Token::Star)) {
                        tokens.push(Token::Star);
                    }
                }
                '?' => tokens.push(Token::Any),
                '[' => {
                    let mut j = i;
                    if j < n && chars[j] == '!' {
                        j += 1;
                    }
                    if j < n && chars[j] == ']' {
                        j += 1;
                    }
                    while j < n && chars[j] != ']' {
                        j += 1;
                    }
                    if j >= n {
                        tokens.push(Token::Char('['));
                        continue;
                    }
                    let mut stuff = &chars[i..j];
                    i = j + 1;
                    let negate = stuff.first() == Some(&'!');
                    if negate {
                        stuff = &stuff[1..];
                    }
                    let mut items = Vec::new();
                    let mut p = 0;
                    while p < stuff.len() {
                        if p + 2 < stuff.len() && stuff[p + 1] == '-' {
                            items.push((stuff[p], stuff[p + 2]));
                            p += 3;
                        } else {
                            items.push((stuff[p], stuff[p]));
                            p += 1;
                        }
                    }
                    tokens.push(Token::Class { negate, items });
                }
                c => tokens.push(Token::Char(c)),
            }
        }
        Pattern(tokens)
    }

    fn matches(&self, name: &str) -> bool {
        let s: Vec<char> = name.chars().collect();
        match_at(&self.0, &s)
    }
}

/// Python's `fnmatch.fnmatchcase(name, pat)`.
pub fn fnmatchcase(name: &str, pat: &str) -> bool {
    Pattern::new(pat).matches(name)
}

fn match_at(tokens: &[Token], s: &[char]) -> bool {
    match tokens.first() {
        None => s.is_empty(),
        Some(Token::Star) => (0..=s.len()).any(|k| match_at(&tokens[1..], &s[k..])),
        Some(t) => {
            let Some(&c) = s.first() else {
                return false;
            };
            let ok = match t {
                Token::Any => true,
                Token::Char(x) => *x == c,
                Token::Class { negate, items } => {
                    items.iter().any(|(lo, hi)| *lo <= c && c <= *hi) != *negate
                }
                Token::Star => unreachable!(),
            };
            ok && match_at(&tokens[1..], &s[1..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_patterns() {
        let m = |p: &str, s: &str| Pattern::new(p).matches(s);
        assert!(m("*.txt", "a.txt"));
        assert!(m("*.txt", ".txt"));
        assert!(!m("*.txt", "a.txt2"));
        assert!(m("a?c", "abc"));
        assert!(m("[a-c]x", "bx"));
        assert!(!m("[!a-c]x", "bx"));
        assert!(m("[!a-c]x", "dx"));
        assert!(m("[]]", "]"));
        assert!(m("[a-]", "-"));
        assert!(m("[", "["));
        assert!(m("**", "anything"));
    }

    #[test]
    fn globbing_a_directory() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-glob-test-{}",
            super::super::fs::unique_suffix()
        ));
        let d = dir.to_string_lossy().into_owned();
        fs::create_dir_all(dir.join("sub")).unwrap();
        for f in ["a.txt", "b.txt", ".hidden.txt", "sub/c.txt", "d.csv"] {
            fs::write(dir.join(f), "").unwrap();
        }
        let mut found = glob(&format!("{d}/*.txt"));
        found.sort();
        assert_eq!(found, [format!("{d}/a.txt"), format!("{d}/b.txt")]);
        assert_eq!(glob(&format!("{d}/*/c.txt")), [format!("{d}/sub/c.txt")]);
        assert_eq!(glob(&format!("{d}/.h*")), [format!("{d}/.hidden.txt")]);
        assert_eq!(glob(&format!("{d}/d.csv")), [format!("{d}/d.csv")]);
        assert!(glob(&format!("{d}/nope*")).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
