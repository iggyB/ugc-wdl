//! Backslash escapes in WDL string literals.
//!
//! miniwdl decodes escapes with Python's `unicode-escape` codec, applied separately
//! to each run of ASCII characters (`\x01`-`\x7f`) so that non-ASCII text passes
//! through untouched. That codec keeps unknown escapes such as `\.` as written,
//! which is why patterns like `sub(x, "\.bam$", "")` load. This module reproduces
//! the same behaviour, including which inputs are errors.

/// Decode escapes the way miniwdl does, or `None` where miniwdl reports "Bad escape
/// sequence in string literal".
///
/// Two escapes that miniwdl takes are refused here too, rather than decoded to
/// something else: `\N{name}`, a character by its Unicode name (the names would
/// need a table of their own), and a `\u` or `\U` escape of a surrogate, which
/// Python can hold in a string and Rust can't.
pub fn decode_escapes(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    for c in s.chars() {
        if ('\u{1}'..='\u{7f}').contains(&c) {
            run.push(c);
        } else {
            if !run.is_empty() {
                out.push_str(&decode_ascii_run(&run)?);
                run.clear();
            }
            out.push(c);
        }
    }
    if !run.is_empty() {
        out.push_str(&decode_ascii_run(&run)?);
    }
    Some(out)
}

fn decode_ascii_run(run: &str) -> Option<String> {
    let b = run.as_bytes();
    let mut out = String::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i] as char);
            i += 1;
            continue;
        }
        let Some(&e) = b.get(i + 1) else {
            // "\\ at end of string"
            return None;
        };
        i += 2;
        match e {
            b'\n' => {}
            b'\\' => out.push('\\'),
            b'\'' => out.push('\''),
            b'"' => out.push('"'),
            b'a' => out.push('\u{7}'),
            b'b' => out.push('\u{8}'),
            b'f' => out.push('\u{c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'v' => out.push('\u{b}'),
            b'0'..=b'7' => {
                let mut value = u32::from(e - b'0');
                for _ in 0..2 {
                    match b.get(i) {
                        Some(&d @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(d - b'0');
                            i += 1;
                        }
                        _ => break,
                    }
                }
                out.push(char::from_u32(value).unwrap());
            }
            b'x' | b'u' | b'U' => {
                let digits = match e {
                    b'x' => 2,
                    b'u' => 4,
                    _ => 8,
                };
                let hex = b.get(i..i + digits)?;
                if !hex.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                let value = u32::from_str_radix(std::str::from_utf8(hex).unwrap(), 16).unwrap();
                // (beyond Unicode, or a surrogate)
                out.push(char::from_u32(value)?);
                i += digits;
            }
            b'N' => return None,
            other => {
                out.push('\\');
                out.push(other as char);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::decode_escapes;

    #[test]
    fn standard_escapes() {
        assert_eq!(
            decode_escapes(r#"a\tb\nc\\d\"e\'f"#).unwrap(),
            "a\tb\nc\\d\"e'f"
        );
        assert_eq!(decode_escapes(r"\x41é\U0001F600\101\0").unwrap(), "Aé😀A\0");
        assert_eq!(
            decode_escapes("line\\\ncontinued").unwrap(),
            "linecontinued"
        );
    }

    #[test]
    fn unknown_escapes_are_kept() {
        assert_eq!(decode_escapes(r"\.bam$").unwrap(), r"\.bam$");
        assert_eq!(decode_escapes(r"\d+\s\w").unwrap(), r"\d+\s\w");
    }

    #[test]
    fn errors_match_python() {
        for bad in [
            r"\",
            r"abc\",
            r"\x4",
            r"\xzz",
            r"\u12",
            r"\U00110000",
            r"\N",
            r"\N{}",
        ] {
            assert_eq!(decode_escapes(bad), None, "{bad}");
        }
    }

    #[test]
    fn what_cannot_be_decoded_is_refused() {
        // (Python gives the degree sign, and a string holding a surrogate)
        for bad in [
            r"\N{DEGREE SIGN}",
            r"\N{no such name}",
            r"\ud800",
            r"\udfff",
            r"\U0000dc00",
        ] {
            assert_eq!(decode_escapes(bad), None, "{bad}");
        }
    }

    #[test]
    fn non_ascii_splits_runs() {
        assert_eq!(decode_escapes("é\\té").unwrap(), "é\té");
        // The backslash ends its ASCII run, so Python sees "\\" at end of string.
        assert_eq!(decode_escapes("\\é"), None);
        assert_eq!(decode_escapes("\\x4é"), None);
    }
}
