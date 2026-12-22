//! Small reproductions of Python built-ins whose behaviour miniwdl exposes: string
//! stripping and `repr`, `int()` and `float()` of strings, float formatting, and
//! integer division.

use std::cmp::Ordering;

/// Python's `str.isspace` for one character.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// Python's `posixpath.normpath`.
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && comps.is_empty()) || comps.last() == Some(&"..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = "/".repeat(initial_slashes) + &comps.join("/");
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// The current directory, as Python's `os.getcwd()` gives it.
pub fn getcwd() -> String {
    std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_string())
}

/// Python's `os.path.dirname`.
pub fn dirname(path: &str) -> &str {
    let head = match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "",
    };
    let trimmed = head.trim_end_matches('/');
    if trimmed.is_empty() { head } else { trimmed }
}

/// Python's `os.path.basename`.
pub fn basename(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// Python's `os.path.join` of two parts.
pub fn join(dir: &str, name: &str) -> String {
    if name.starts_with('/') || dir.is_empty() {
        name.to_string()
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Python's `os.path.abspath`: absolute and normalized, without resolving links.
pub fn abspath(path: &str) -> String {
    if path.starts_with('/') {
        normpath(path)
    } else {
        normpath(&join(&getcwd(), path))
    }
}

/// Python's `os.path.relpath(path, start)`.
pub fn relpath(path: &str, start: &str) -> String {
    let split = |p: &str| -> Vec<String> {
        abspath(p)
            .split('/')
            .filter(|c| !c.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (path, start) = (split(path), split(start));
    let common = path.iter().zip(&start).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; start.len() - common];
    parts.extend(path[common..].iter().map(String::as_str));
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Python's `os.path.realpath`, which also resolves what exists of a path that
/// doesn't.
pub fn realpath(path: &str) -> std::path::PathBuf {
    let path = std::path::PathBuf::from(abspath(path));
    let mut existing = path.as_path();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return rest
                .iter()
                .rev()
                .fold(real, |p: std::path::PathBuf, c| p.join(c));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path,
        }
    }
}

/// miniwdl's `path_really_within`: after resolving links, whether `path` is
/// `dir` or inside it.
pub fn path_really_within(path: &str, dir: &str) -> bool {
    realpath(path).starts_with(realpath(dir))
}

/// Python's `str.strip()`.
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// Python's `repr` of a string.
pub fn repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if !is_printable(c) => {
                let n = c as u32;
                if n < 0x100 {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Approximately Python's `str.isprintable` for one character: control, format
/// and separator characters other than the ASCII space are not printable.
fn is_printable(c: char) -> bool {
    let n = c as u32;
    !(n < 0x20
        || (0x7f..0xa1).contains(&n)
        || n == 0xad
        || n == 0x61c
        || n == 0x1680
        || n == 0x180e
        || (0x2000..0x2010).contains(&n)
        || (0x2028..0x2030).contains(&n)
        || (0x205f..0x2070).contains(&n)
        || n == 0x3000
        || n == 0xfeff
        || (0xfff9..0xfffc).contains(&n)
        || (0xe000..0xf900).contains(&n))
}

/// The value of a decimal digit of any script (Unicode category Nd).
pub fn decimal(c: char) -> Option<u32> {
    // the zero of each run of ten decimal digits, in Unicode 14 (Python 3.11)
    const ZEROS: &[u32] = &[
        0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
        0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
        0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0,
        0xff10, 0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0,
        0x11650, 0x116c0, 0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0, 0x16a60, 0x16ac0,
        0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e950, 0x1fbf0,
    ];
    let c = c as u32;
    if c < 0x80 {
        return (0x30..0x3a).contains(&c).then(|| c - 0x30);
    }
    ZEROS
        .iter()
        .find(|&&z| (z..z + 10).contains(&c))
        .map(|z| c - z)
}

/// Python's `str.isdigit` for one character: decimal digits, and other digits such
/// as superscripts.
pub fn is_digit(c: char) -> bool {
    // the other digits, in Unicode 14 (Python 3.11)
    const OTHER: &[(u32, u32)] = &[
        (0xb2, 0xb3),
        (0xb9, 0xb9),
        (0x1369, 0x1371),
        (0x19da, 0x19da),
        (0x2070, 0x2070),
        (0x2074, 0x2079),
        (0x2080, 0x2089),
        (0x2460, 0x2468),
        (0x2474, 0x247c),
        (0x2488, 0x2490),
        (0x24ea, 0x24ea),
        (0x24f5, 0x24fd),
        (0x24ff, 0x24ff),
        (0x2776, 0x277e),
        (0x2780, 0x2788),
        (0x278a, 0x2792),
        (0x10a40, 0x10a43),
        (0x10e60, 0x10e68),
        (0x11052, 0x1105a),
        (0x1f100, 0x1f10a),
    ];
    decimal(c).is_some() || OTHER.iter().any(|&(a, b)| (a..=b).contains(&(c as u32)))
}

/// Digits (of any script) with single underscores allowed between them, as
/// Python's numeric literals and `int()`/`float()` accept, converted to ASCII.
fn digit_part(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut prev_digit = false;
    for c in s.chars() {
        if c == '_' {
            if !prev_digit {
                return None;
            }
            prev_digit = false;
            continue;
        }
        out.push(char::from_digit(decimal(c)?, 10)?);
        prev_digit = true;
    }
    (prev_digit && !out.is_empty()).then_some(out)
}

/// The result of converting a string to an `int`, with Python's error message on
/// failure. Python's integers are unbounded; values beyond 64 bits are an error.
pub fn parse_int(s: &str) -> Result<i64, String> {
    let fail = || format!("invalid literal for int() with base 10: {}", repr(s));
    let t = strip(s);
    let (neg, digits) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let ascii = digit_part(digits).ok_or_else(fail)?;
    let text = if neg { format!("-{ascii}") } else { ascii };
    text.parse::<i64>().map_err(|_| INT_OVERFLOW.to_string())
}

/// The error for integer results beyond 64 bits, which Python would compute.
pub const INT_OVERFLOW: &str = "integer overflow (Int values are limited to 64 bits)";

/// The result of converting a string to a `float`, with Python's error message on
/// failure.
pub fn parse_float(s: &str) -> Result<f64, String> {
    let fail = || format!("could not convert string to float: {}", repr(s));
    let t = strip(s);
    let (neg, body) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let sign = if neg { -1.0 } else { 1.0 };
    match body.to_ascii_lowercase().as_str() {
        "inf" | "infinity" => return Ok(sign * f64::INFINITY),
        "nan" => return Ok(f64::NAN),
        _ => {}
    }
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let (int_part, frac_part) = match mantissa.find('.') {
        Some(i) => (&mantissa[..i], Some(&mantissa[i + 1..])),
        None => (mantissa, None),
    };
    let int_ascii = match int_part {
        "" => String::new(),
        p => digit_part(p).ok_or_else(fail)?,
    };
    let frac_ascii = match frac_part {
        None | Some("") => String::new(),
        Some(p) => digit_part(p).ok_or_else(fail)?,
    };
    if int_ascii.is_empty() && frac_ascii.is_empty() {
        return Err(fail());
    }
    let mut text = format!("{int_ascii}.{frac_ascii}");
    if text.starts_with('.') {
        text.insert(0, '0');
    }
    if let Some(e) = exponent {
        let (eneg, edigits) = match e.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, e.strip_prefix('+').unwrap_or(e)),
        };
        let eascii = digit_part(edigits).ok_or_else(fail)?;
        text.push('e');
        if eneg {
            text.push('-');
        }
        text.push_str(&eascii);
    }
    text.parse::<f64>().map(|x| sign * x).map_err(|_| fail())
}

/// Python's `repr` of a float (the shortest string that reads back as the same
/// value), as `json.dumps` writes finite floats.
pub fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.into();
    }
    // Rust's `{:e}` gives the shortest round-trip digits, e.g. "-1.2345e3"
    let sci = format!("{x:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let (neg, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => (true, m),
        None => (false, mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if (-4..16).contains(&exp) {
        let n = digits.len() as i32;
        if exp < 0 {
            out.push_str("0.");
            out.push_str(&"0".repeat((-exp - 1) as usize));
            out.push_str(&digits);
        } else if exp + 1 >= n {
            out.push_str(&digits);
            out.push_str(&"0".repeat((exp + 1 - n) as usize));
            out.push_str(".0");
        } else {
            let (a, b) = digits.split_at((exp + 1) as usize);
            out.push_str(a);
            out.push('.');
            out.push_str(b);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push_str(&format!(
            "e{}{:02}",
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        ));
    }
    out
}

/// Python's `"{:.6f}".format(x)`, which is how miniwdl turns a Float into a String.
pub fn float_str(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    format!("{x:.6}")
}

/// Python's `a // b` for integers.
pub fn floor_div(a: i64, b: i64) -> Result<i64, String> {
    if b == 0 {
        return Err("integer division or modulo by zero".into());
    }
    let q = a.checked_div(b).ok_or(INT_OVERFLOW)?;
    Ok(if (a % b != 0) && ((a < 0) != (b < 0)) {
        q - 1
    } else {
        q
    })
}

/// Python's `a % b` for integers (the result has the sign of `b`), with Python
/// 3.11's message for a zero divisor.
pub fn floor_mod(a: i64, b: i64) -> Result<i64, String> {
    if b == 0 {
        return Err("integer modulo by zero".into());
    }
    let r = a.checked_rem(b).unwrap_or(0);
    Ok(if r != 0 && ((r < 0) != (b < 0)) {
        r + b
    } else {
        r
    })
}

/// Python's `a ** b` for integers with `b >= 0`.
pub fn int_pow(a: i64, b: i64) -> Result<i64, String> {
    match a {
        0 => Ok(i64::from(b == 0)),
        1 => Ok(1),
        -1 => Ok(if b % 2 == 0 { 1 } else { -1 }),
        _ => u32::try_from(b)
            .ok()
            .and_then(|b| a.checked_pow(b))
            .ok_or_else(|| INT_OVERFLOW.into()),
    }
}

/// Python's `a ** b` for floats (CPython's `float_pow`): `None` where Python
/// gives a complex number (a negative base and a fractional exponent).
pub fn float_pow(a: f64, b: f64) -> Result<Option<f64>, String> {
    let odd = |x: f64| x.abs() % 2.0 == 1.0;
    if b == 0.0 {
        return Ok(Some(1.0));
    }
    if a.is_nan() {
        return Ok(Some(a));
    }
    if b.is_nan() {
        return Ok(Some(if a == 1.0 { 1.0 } else { b }));
    }
    if b.is_infinite() {
        let a = a.abs();
        return Ok(Some(if a == 1.0 {
            1.0
        } else if (b > 0.0) == (a > 1.0) {
            b.abs()
        } else {
            0.0
        }));
    }
    if a.is_infinite() {
        return Ok(Some(match (b > 0.0, odd(b)) {
            (true, true) => a,
            (true, false) => a.abs(),
            (false, true) => 0.0_f64.copysign(a),
            (false, false) => 0.0,
        }));
    }
    if a == 0.0 {
        if b < 0.0 {
            return Err("0.0 cannot be raised to a negative power".into());
        }
        return Ok(Some(if odd(b) { a } else { 0.0 }));
    }
    let mut base = a;
    let mut negate = false;
    if a < 0.0 {
        if b != b.floor() {
            // complex: |a|**b times a unit vector, which overflows with |a|**b
            if (-a).powf(b).is_infinite() {
                return Err("complex exponentiation".into());
            }
            return Ok(None);
        }
        base = -a;
        negate = odd(b);
    }
    if base == 1.0 {
        return Ok(Some(if negate { -1.0 } else { 1.0 }));
    }
    let ans = base.powf(b);
    if ans.is_infinite() {
        return Err("(34, 'Numerical result out of range')".into());
    }
    Ok(Some(if negate { -ans } else { ans }))
}

/// Python's exact comparison of an int with a float.
pub fn cmp_int_float(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    if f.is_infinite() {
        return Some(if f > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    // compare the integer with the float's integer part, then its fraction
    let t = f.trunc();
    if t >= 9.3e18 {
        return Some(Ordering::Less);
    }
    if t <= -9.3e18 {
        return Some(Ordering::Greater);
    }
    let ti = t as i128;
    match (i as i128).cmp(&ti) {
        Ordering::Equal => Some(if f > t {
            Ordering::Less
        } else if f < t {
            Ordering::Greater
        } else {
            Ordering::Equal
        }),
        o => Some(o),
    }
}

/// Python's `int()` of a float, as `math.floor` and `math.ceil` report failures.
pub fn float_to_int(x: f64) -> Result<i64, String> {
    if x.is_nan() {
        return Err("cannot convert float NaN to integer".into());
    }
    if x.is_infinite() {
        return Err("cannot convert float infinity to integer".into());
    }
    if !(-9.223372036854776e18..9.223372036854776e18).contains(&x) {
        return Err(INT_OVERFLOW.into());
    }
    Ok(x as i64)
}

/// JSON string literal as Python's `json.dumps` writes it (non-ASCII escaped).
pub fn json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let n = c as u32;
                if n > 0xffff {
                    let v = n - 0x10000;
                    let hi = 0xd800 + (v >> 10);
                    let lo = 0xdc00 + (v & 0x3ff);
                    out.push_str(&format!("\\u{hi:04x}\\u{lo:04x}"));
                } else {
                    out.push_str(&format!("\\u{n:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Decode a file's contents as Python does reading it in text mode (UTF-8 with
/// universal newlines), with its message for invalid UTF-8.
pub fn decode_text(bytes: &[u8]) -> Result<String, String> {
    crate::source_text(bytes).map_err(|e| {
        let at = e.valid_up_to();
        let byte = bytes[at];
        let (reason, end) = if matches!(byte, 0x80..=0xc1 | 0xf5..) {
            ("invalid start byte", at)
        } else {
            match e.error_len() {
                None => ("unexpected end of data", bytes.len() - 1),
                Some(n) => ("invalid continuation byte", at + n - 1),
            }
        };
        if end > at {
            format!("'utf-8' codec can't decode bytes in position {at}-{end}: {reason}")
        } else {
            format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {at}: {reason}")
        }
    })
}

/// The class of the exception Python raises for an error from the system:
/// `OSError`, or its subclass for the error number where there is one (as
/// `PermissionError` for `EACCES` and `EPERM`).
pub fn os_error_class(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind as Kind;
    // (ESRCH and ECHILD, and then ESHUTDOWN, EALREADY and EINPROGRESS, none
    // of which Rust has a kind for)
    #[cfg(target_os = "macos")]
    const SOCKETS: [i32; 3] = [58, 37, 36];
    #[cfg(not(target_os = "macos"))]
    const SOCKETS: [i32; 3] = [108, 114, 115];
    match e.raw_os_error() {
        None => return "OSError",
        Some(3) => return "ProcessLookupError",
        Some(10) => return "ChildProcessError",
        Some(code) if code == SOCKETS[0] => return "BrokenPipeError",
        Some(code) if SOCKETS[1..].contains(&code) => return "BlockingIOError",
        Some(_) => {}
    }
    match e.kind() {
        Kind::NotFound => "FileNotFoundError",
        Kind::PermissionDenied => "PermissionError",
        Kind::AlreadyExists => "FileExistsError",
        Kind::NotADirectory => "NotADirectoryError",
        Kind::IsADirectory => "IsADirectoryError",
        Kind::Interrupted => "InterruptedError",
        Kind::WouldBlock => "BlockingIOError",
        Kind::BrokenPipe => "BrokenPipeError",
        Kind::ConnectionAborted => "ConnectionAbortedError",
        Kind::ConnectionRefused => "ConnectionRefusedError",
        Kind::ConnectionReset => "ConnectionResetError",
        Kind::TimedOut => "TimeoutError",
        _ => "OSError",
    }
}

/// What the GNU C library, which Python is nearly always built with on Linux,
/// calls each error number. The release binaries are built with musl, which
/// words some differently ("Symbolic link loop" for "Too many levels of
/// symbolic links").
#[cfg(target_os = "linux")]
#[rustfmt::skip]
const GLIBC_ERRORS: [&str; 134] = [
    "Success", "Operation not permitted", "No such file or directory", "No such process",
    "Interrupted system call", "Input/output error", "No such device or address",
    "Argument list too long", "Exec format error", "Bad file descriptor", "No child processes",
    "Resource temporarily unavailable", "Cannot allocate memory", "Permission denied",
    "Bad address", "Block device required", "Device or resource busy", "File exists",
    "Invalid cross-device link", "No such device", "Not a directory", "Is a directory",
    "Invalid argument", "Too many open files in system", "Too many open files",
    "Inappropriate ioctl for device", "Text file busy", "File too large",
    "No space left on device", "Illegal seek", "Read-only file system", "Too many links",
    "Broken pipe", "Numerical argument out of domain", "Numerical result out of range",
    "Resource deadlock avoided", "File name too long", "No locks available",
    "Function not implemented", "Directory not empty", "Too many levels of symbolic links",
    "Unknown error 41", "No message of desired type", "Identifier removed",
    "Channel number out of range", "Level 2 not synchronized", "Level 3 halted",
    "Level 3 reset", "Link number out of range", "Protocol driver not attached",
    "No CSI structure available", "Level 2 halted", "Invalid exchange",
    "Invalid request descriptor", "Exchange full", "No anode", "Invalid request code",
    "Invalid slot", "Unknown error 58", "Bad font file format", "Device not a stream",
    "No data available", "Timer expired", "Out of streams resources",
    "Machine is not on the network", "Package not installed", "Object is remote",
    "Link has been severed", "Advertise error", "Srmount error", "Communication error on send",
    "Protocol error", "Multihop attempted", "RFS specific error", "Bad message",
    "Value too large for defined data type", "Name not unique on network",
    "File descriptor in bad state", "Remote address changed",
    "Can not access a needed shared library", "Accessing a corrupted shared library",
    ".lib section in a.out corrupted", "Attempting to link in too many shared libraries",
    "Cannot exec a shared library directly",
    "Invalid or incomplete multibyte or wide character",
    "Interrupted system call should be restarted", "Streams pipe error", "Too many users",
    "Socket operation on non-socket", "Destination address required", "Message too long",
    "Protocol wrong type for socket", "Protocol not available", "Protocol not supported",
    "Socket type not supported", "Operation not supported", "Protocol family not supported",
    "Address family not supported by protocol", "Address already in use",
    "Cannot assign requested address", "Network is down", "Network is unreachable",
    "Network dropped connection on reset", "Software caused connection abort",
    "Connection reset by peer", "No buffer space available",
    "Transport endpoint is already connected", "Transport endpoint is not connected",
    "Cannot send after transport endpoint shutdown", "Too many references: cannot splice",
    "Connection timed out", "Connection refused", "Host is down", "No route to host",
    "Operation already in progress", "Operation now in progress", "Stale file handle",
    "Structure needs cleaning", "Not a XENIX named type file", "No XENIX semaphores available",
    "Is a named type file", "Remote I/O error", "Disk quota exceeded", "No medium found",
    "Wrong medium type", "Operation canceled", "Required key not available", "Key has expired",
    "Key has been revoked", "Key was rejected by service", "Owner died",
    "State not recoverable", "Operation not possible due to RF-kill",
    "Memory page has hardware error",
];

/// Python's `os.strerror` for an error from the system with this number.
fn strerror(e: &std::io::Error, code: i32) -> String {
    #[cfg(target_os = "linux")]
    if let Some(text) = usize::try_from(code).ok().and_then(|n| GLIBC_ERRORS.get(n)) {
        return (*text).to_string();
    }
    let text = e.to_string();
    let suffix = format!(" (os error {code})");
    text.strip_suffix(&suffix).unwrap_or(&text).to_string()
}

/// Python's message for an `OSError` about a file, e.g.
/// `[Errno 13] Permission denied: '/x.wdl'`.
pub fn os_error(e: &std::io::Error, path: &str) -> String {
    match e.raw_os_error() {
        Some(code) => format!("[Errno {code}] {}: {}", strerror(e, code), repr(path)),
        None => e.to_string(),
    }
}

/// Python's message for an `OSError` about two files, as from a link or a
/// rename, e.g. `[Errno 18] Invalid cross-device link: '/a' -> '/b'`.
pub fn os_error_from_to(e: &std::io::Error, from: &str, to: &str) -> String {
    match e.raw_os_error() {
        Some(code) => format!(
            "[Errno {code}] {}: {} -> {}",
            strerror(e, code),
            repr(from),
            repr(to)
        ),
        None => e.to_string(),
    }
}

/// Python's message for an `OSError` that names no file, e.g. `[Errno 13]
/// Permission denied`.
pub fn os_error_without_path(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("[Errno {code}] {}", strerror(e, code)),
        None => e.to_string(),
    }
}

/// Python's `textwrap.wrap(text, width)`: lines of at most `width` characters,
/// broken at whitespace, after hyphens within words, and inside words too long
/// for a line. (Python's `\w` is approximated by Rust's alphanumeric characters,
/// which also include a few combining marks.)
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut chunks = wrap_chunks(text);
    chunks.reverse();
    let blank = |c: &[char]| c.iter().all(|&c| is_space(c));
    let mut lines = Vec::new();
    while !chunks.is_empty() {
        let mut line: Vec<Vec<char>> = Vec::new();
        let mut len = 0;
        if !lines.is_empty() && blank(chunks.last().unwrap()) {
            chunks.pop();
        }
        while let Some(c) = chunks.last() {
            if len + c.len() > width {
                break;
            }
            len += c.len();
            line.push(chunks.pop().unwrap());
        }
        if let Some(chunk) = chunks.last_mut().filter(|c| c.len() > width) {
            // a long word: as much of it as fits, perhaps up to a hyphen
            let space = width.max(1) - len;
            let mut end = space;
            if let Some(h) = chunk[..space].iter().rposition(|&c| c == '-')
                && h > 0
                && chunk[..h].iter().any(|&c| c != '-')
            {
                end = h + 1;
            }
            let rest = chunk.split_off(end);
            line.push(std::mem::replace(chunk, rest));
        }
        if line.last().is_some_and(|c| blank(c)) {
            line.pop();
        }
        if !line.is_empty() {
            lines.push(line.concat().into_iter().collect());
        }
    }
    lines
}

/// `textwrap`'s chunks of a text: runs of whitespace, and words, split after
/// their hyphens and before em-dashes (its `wordsep_re`).
fn wrap_chunks(text: &str) -> Vec<Vec<char>> {
    // tabs expanded and whitespace made spaces
    let mut t = Vec::new();
    let mut column = 0;
    for c in text.chars() {
        match c {
            '\t' => {
                t.extend(std::iter::repeat_n(' ', 8 - column % 8));
                column += 8 - column % 8;
            }
            '\n' | '\r' => {
                t.push(' ');
                column = 0;
            }
            '\x0b' | '\x0c' => {
                t.push(' ');
                column += 1;
            }
            c => {
                t.push(c);
                column += 1;
            }
        }
    }
    let at = |i: usize| t.get(i).copied();
    let word = |i: usize| at(i).is_some_and(|c| c.is_alphanumeric() || c == '_');
    let letter = |i: usize| word(i) && decimal(t[i]).is_none();
    let punct = |i: usize| word(i) || at(i).is_some_and(|c| "!\"'&.,?".contains(c));
    let dash = |i: usize| at(i) == Some('-');
    // two or more hyphens and then a word character
    let em_dash = |i: usize| {
        let n = t[i..].iter().take_while(|&&c| c == '-').count();
        (n >= 2 && word(i + n)).then_some(n)
    };
    let mut chunks = Vec::new();
    let mut s = 0;
    while s < t.len() {
        let e = if t[s] == ' ' {
            s + t[s..].iter().take_while(|&&c| c == ' ').count()
        } else if let Some(n) = em_dash(s).filter(|_| s > 0 && punct(s - 1)) {
            s + n
        } else {
            let mut e = s + 1;
            loop {
                let hyphenated = dash(e)
                    && ((e >= 2 && letter(e - 2) && letter(e - 1))
                        || (e >= 3 && letter(e - 3) && dash(e - 2) && letter(e - 1)))
                    && letter(e + 1)
                    && (letter(e + 2) || (dash(e + 2) && letter(e + 3)));
                if hyphenated {
                    break e + 1;
                }
                if at(e).is_none_or(|c| c == ' ') || (punct(e - 1) && em_dash(e).is_some()) {
                    break e;
                }
                e += 1;
            }
        };
        chunks.push(t[s..e].to_vec());
        s = e;
    }
    chunks
}

/// A hundred names to try for a new temporary file or directory, as Python's
/// `tempfile` makes them: `prefix` and eight random characters.
pub fn temp_names(prefix: &str) -> impl Iterator<Item = String> + '_ {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
        ^ (u64::from(std::process::id()) << 32)
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..100).map(move |_| {
        let mut name = String::from(prefix);
        for _ in 0..8 {
            // xorshift
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            name.push(CHARS[(seed % CHARS.len() as u64) as usize] as char);
        }
        name
    })
}

/// Python's `shlex.quote(s)`: `s` as one word for `sh`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if s.chars().all(safe) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Python's `shlex.split(s)`: words split at whitespace, with quotes and
/// backslashes as in `sh`, or Python's error message.
pub fn shlex_split(s: &str) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Space,
        Word,
        Quote(char),
        Escape,
    }
    let whitespace = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n');
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut state = State::Space;
    // where a backslash came from: a word, or inside double quotes
    let mut escaped = State::Word;
    for c in s.chars() {
        match state {
            State::Space | State::Word => {
                if whitespace(c) {
                    if state == State::Word || quoted {
                        words.push(std::mem::take(&mut word));
                        quoted = false;
                    }
                    state = State::Space;
                } else if c == '\\' {
                    escaped = State::Word;
                    state = State::Escape;
                } else if c == '\'' || c == '"' {
                    state = State::Quote(c);
                } else {
                    word.push(c);
                    state = State::Word;
                }
            }
            State::Quote(q) => {
                quoted = true;
                if c == q {
                    state = State::Word;
                } else if c == '\\' && q == '"' {
                    escaped = state;
                    state = State::Escape;
                } else {
                    word.push(c);
                }
            }
            State::Escape => {
                // within double quotes, only the quote and the backslash itself
                // can be escaped
                if let State::Quote(q) = escaped
                    && c != q
                    && c != '\\'
                {
                    word.push('\\');
                }
                word.push(c);
                state = escaped;
            }
        }
    }
    match state {
        State::Quote(_) => Err("No closing quotation".into()),
        State::Escape => Err("No escaped character".into()),
        _ => {
            if state == State::Word || quoted {
                words.push(word);
            }
            Ok(words)
        }
    }
}

const USES_RELATIVE: &[&str] = &[
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];
const USES_NETLOC: &[&str] = &[
    "", "ftp", "http", "gopher", "nntp", "telnet", "imap", "wais", "file", "mms", "https", "shttp",
    "snews", "prospero", "rtsp", "rtsps", "rtspu", "rsync", "svn", "svn+ssh", "sftp", "nfs", "git",
    "git+ssh", "ws", "wss",
];
const USES_PARAMS: &[&str] = &[
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
];

/// A URL split as Python's `urllib.parse.urlparse` splits it.
#[derive(Debug, Default)]
struct UrlParts {
    scheme: String,
    netloc: String,
    path: String,
    params: String,
    query: String,
    fragment: String,
}

impl UrlParts {
    /// `urlparse(url, scheme)`, without its checks of IPv6 and Unicode host names.
    fn parse(url: &str, scheme: &str) -> UrlParts {
        let unsafe_char = |c: char| matches!(c, '\t' | '\r' | '\n');
        let url: String = url
            .trim_start_matches(|c: char| c <= ' ')
            .chars()
            .filter(|&c| !unsafe_char(c))
            .collect();
        let mut parts = UrlParts {
            scheme: scheme
                .trim_matches(|c: char| c <= ' ')
                .chars()
                .filter(|&c| !unsafe_char(c))
                .collect(),
            ..UrlParts::default()
        };
        let mut rest = url.as_str();
        if let Some(i) = rest.find(':') {
            let name = &rest[..i];
            let scheme_char = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
            if name.starts_with(|c: char| c.is_ascii_alphabetic()) && name.chars().all(scheme_char)
            {
                parts.scheme = name.to_ascii_lowercase();
                rest = &rest[i + 1..];
            }
        }
        if let Some(after) = rest.strip_prefix("//") {
            let end = after.find(['/', '?', '#']).unwrap_or(after.len());
            parts.netloc = after[..end].to_string();
            rest = &after[end..];
        }
        if let Some((before, fragment)) = rest.split_once('#') {
            parts.fragment = fragment.to_string();
            rest = before;
        }
        if let Some((before, query)) = rest.split_once('?') {
            parts.query = query.to_string();
            rest = before;
        }
        parts.path = rest.to_string();
        if USES_PARAMS.contains(&parts.scheme.as_str()) && rest.contains(';') {
            let from = rest.rfind('/').unwrap_or(0);
            if let Some(i) = rest[from..].find(';') {
                parts.path = rest[..from + i].to_string();
                parts.params = rest[from + i + 1..].to_string();
            }
        }
        parts
    }

    /// `urlunparse`.
    fn unparse(&self) -> String {
        let mut url = self.path.clone();
        if !self.params.is_empty() {
            url = format!("{url};{}", self.params);
        }
        if !self.netloc.is_empty()
            || (!self.scheme.is_empty() && USES_NETLOC.contains(&self.scheme.as_str()))
            || url.starts_with("//")
        {
            if !url.is_empty() && !url.starts_with('/') {
                url.insert(0, '/');
            }
            url = format!("//{}{url}", self.netloc);
        }
        if !self.scheme.is_empty() {
            url = format!("{}:{url}", self.scheme);
        }
        if !self.query.is_empty() {
            url = format!("{url}?{}", self.query);
        }
        if !self.fragment.is_empty() {
            url = format!("{url}#{}", self.fragment);
        }
        url
    }
}

/// Python's `urllib.parse.urljoin(base, url)` (as of Python 3.11): `url` resolved
/// against `base`.
pub fn urljoin(base: &str, url: &str) -> String {
    if base.is_empty() {
        return url.to_string();
    }
    if url.is_empty() {
        return base.to_string();
    }
    let b = UrlParts::parse(base, "");
    let mut u = UrlParts::parse(url, &b.scheme);
    if u.scheme != b.scheme || !USES_RELATIVE.contains(&u.scheme.as_str()) {
        return url.to_string();
    }
    if USES_NETLOC.contains(&u.scheme.as_str()) {
        if !u.netloc.is_empty() {
            return u.unparse();
        }
        u.netloc = b.netloc.clone();
    }
    if u.path.is_empty() && u.params.is_empty() {
        u.path = b.path;
        u.params = b.params;
        if u.query.is_empty() {
            u.query = b.query;
        }
        return u.unparse();
    }
    let path = std::mem::take(&mut u.path);
    let segments: Vec<&str> = if path.starts_with('/') {
        path.split('/').collect()
    } else {
        let mut base_parts: Vec<&str> = b.path.split('/').collect();
        if base_parts.last() != Some(&"") {
            // the base's last segment isn't a directory
            base_parts.pop();
        }
        let mut segments = base_parts;
        segments.extend(path.split('/'));
        // drop the empty segments in between, which would double slashes
        let n = segments.len();
        if n > 2 {
            let last = segments[n - 1];
            segments = std::iter::once(segments[0])
                .chain(segments[1..n - 1].iter().copied().filter(|s| !s.is_empty()))
                .chain(std::iter::once(last))
                .collect();
        }
        segments
    };
    let mut resolved: Vec<&str> = Vec::new();
    for &seg in &segments {
        match seg {
            ".." => {
                resolved.pop();
            }
            "." => {}
            _ => resolved.push(seg),
        }
    }
    if matches!(segments.last(), Some(&".") | Some(&"..")) {
        resolved.push("");
    }
    let joined = resolved.join("/");
    u.path = if joined.is_empty() {
        "/".to_string()
    } else {
        joined
    };
    u.unparse()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_errors_as_python_has_them() {
        let e = |code| std::io::Error::from_raw_os_error(code);
        assert_eq!(os_error_class(&e(2)), "FileNotFoundError");
        for (code, class) in [
            (1, "PermissionError"),
            (3, "ProcessLookupError"),
            (4, "InterruptedError"),
            (10, "ChildProcessError"),
            (13, "PermissionError"),
            (17, "FileExistsError"),
            (20, "NotADirectoryError"),
            (21, "IsADirectoryError"),
            (32, "BrokenPipeError"),
            (28, "OSError"),
        ] {
            assert_eq!(os_error_class(&e(code)), class, "{code}");
        }
        assert_eq!(os_error_class(&std::io::Error::other("x")), "OSError");
        assert_eq!(
            os_error(&e(13), "/it's.wdl"),
            r#"[Errno 13] Permission denied: "/it's.wdl""#
        );
        assert_eq!(
            os_error_without_path(&e(28)),
            "[Errno 28] No space left on device"
        );
        assert_eq!(os_error(&std::io::Error::other("odd"), "/x"), "odd");
        // where the C libraries differ, the GNU one's words
        if cfg!(target_os = "linux") {
            for (code, text) in [
                (5, "Input/output error"),
                (16, "Device or resource busy"),
                (24, "Too many open files"),
                (36, "File name too long"),
                (40, "Too many levels of symbolic links"),
                (122, "Disk quota exceeded"),
            ] {
                assert_eq!(
                    os_error_without_path(&e(code)),
                    format!("[Errno {code}] {text}")
                );
            }
            for (code, class) in [
                (108, "BrokenPipeError"),
                (110, "TimeoutError"),
                (111, "ConnectionRefusedError"),
                (115, "BlockingIOError"),
            ] {
                assert_eq!(os_error_class(&e(code)), class, "{code}");
            }
        }
    }

    #[test]
    fn urljoin_like_python() {
        // RFC 3986's examples, and others, with the results of Python 3.11's urljoin
        let base = "http://a/b/c/d;p?q";
        for (url, want) in [
            ("g:h", "g:h"),
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y#s", "http://a/b/c/g?y#s"),
            (";x", "http://a/b/c/;x"),
            ("", "http://a/b/c/d;p?q"),
            ("..", "http://a/b/"),
            ("../../../../g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g#s/../x", "http://a/b/c/g#s/../x"),
            ("http:g", "http://a/b/c/g"),
            ("a//b/../c", "http://a/b/c/a/c"),
            ("\tli\nb.wdl", "http://a/b/c/lib.wdl"),
            ("HTTP://X/y", "http://X/y"),
            ("file:///etc/x", "file:///etc/x"),
        ] {
            assert_eq!(urljoin(base, url), want, "{url:?}");
        }
        assert_eq!(urljoin("http://h", "x.wdl"), "http://h/x.wdl");
        assert_eq!(
            urljoin("https://h.org/a/b.wdl?x=1#f", "../S.wdl"),
            "https://h.org/S.wdl"
        );
    }

    #[test]
    fn shlex() {
        let split = |s: &str| shlex_split(s).unwrap();
        // the extra_args example in miniwdl-slurm's README
        assert_eq!(
            split("--partition heavy_users,gpu --comment 'run with miniwdl'"),
            [
                "--partition",
                "heavy_users,gpu",
                "--comment",
                "run with miniwdl"
            ]
        );
        assert_eq!(split("  a\tb\n "), ["a", "b"]);
        assert_eq!(split(""), Vec::<String>::new());
        assert_eq!(split("a\"b c\"d '' \"\""), ["ab cd", "", ""]);
        assert_eq!(
            split(r#"\'a\ b "\"\\\$x" '\n'"#),
            ["'a b", r#""\\$x"#, r"\n"]
        );
        assert_eq!(split("#x a#b"), ["#x", "a#b"]);
        assert_eq!(shlex_split("'a").unwrap_err(), "No closing quotation");
        assert_eq!(shlex_split("a\\").unwrap_err(), "No escaped character");
    }

    #[test]
    fn floats() {
        let cases = [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (123456789012345678.0, "1.2345678901234568e+17"),
            (1e-4, "0.0001"),
            (1.5e-5, "1.5e-05"),
            (-2.5, "-2.5"),
            (1e300 * 10.0, "1e+301"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0 / 3.0, "0.3333333333333333"),
            (5e-324, "5e-324"),
        ];
        for (x, s) in cases {
            assert_eq!(float_repr(x), s, "{x}");
        }
        assert_eq!(float_str(1.5), "1.500000");
        assert_eq!(float_str(1e20), "100000000000000000000.000000");
        assert_eq!(float_str(f64::NEG_INFINITY), "-inf");
        assert_eq!(float_str(f64::NAN), "nan");
    }

    #[test]
    fn parsing() {
        assert_eq!(parse_int(" 42\n"), Ok(42));
        assert_eq!(parse_int("-1_000"), Ok(-1000));
        assert_eq!(parse_int("\u{663}"), Ok(3));
        assert_eq!(
            parse_int("4.0"),
            Err("invalid literal for int() with base 10: '4.0'".into())
        );
        assert!(parse_int("1__0").is_err());
        assert!(parse_int("_1").is_err());
        assert_eq!(parse_float("1e3"), Ok(1000.0));
        assert_eq!(parse_float(" .5 "), Ok(0.5));
        assert_eq!(parse_float("5."), Ok(5.0));
        assert_eq!(parse_float("-Infinity"), Ok(f64::NEG_INFINITY));
        assert!(parse_float("nan").unwrap().is_nan());
        assert_eq!(parse_float("1_0.2_5"), Ok(10.25));
        assert_eq!(
            parse_float("x"),
            Err("could not convert string to float: 'x'".into())
        );
        assert!(parse_float(".").is_err());
        assert!(parse_float("1e").is_err());
        assert!(parse_float("infinit").is_err());
    }

    #[test]
    fn arithmetic() {
        assert_eq!(floor_div(-7, 2), Ok(-4));
        assert_eq!(floor_mod(-7, 2), Ok(1));
        assert_eq!(floor_div(7, -2), Ok(-4));
        assert_eq!(floor_mod(7, -2), Ok(-1));
        assert_eq!(floor_mod(i64::MIN, -1), Ok(0));
        assert!(floor_div(i64::MIN, -1).is_err());
        assert_eq!(
            cmp_int_float(9007199254740993, 9007199254740992.0),
            Some(Ordering::Greater)
        );
        assert_eq!(cmp_int_float(2, 2.5), Some(Ordering::Less));
        assert_eq!(cmp_int_float(-3, -2.5), Some(Ordering::Less));
        assert_eq!(cmp_int_float(3, 3.0), Some(Ordering::Equal));
    }

    #[test]
    fn strings() {
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(repr("a\u{1}"), "'a\\x01'");
        let mut s = String::new();
        json_string("é\"\u{1F600}", &mut s);
        assert_eq!(s, "\"\\u00e9\\\"\\ud83d\\ude00\"");
    }

    #[test]
    fn wrapping() {
        // (as Python 3.11's textwrap.wrap)
        assert_eq!(wrap("a bb ccc", 4), ["a bb", "ccc"]);
        assert_eq!(wrap("  a\tb\n", 4), ["  a", "b"]);
        assert_eq!(
            wrap("well-known x-y foo--bar", 6),
            ["well-", "known", "x-y", "foo--", "bar"]
        );
        assert_eq!(wrap("[[[[[[[[[[ x", 4), ["[[[[", "[[[[", "[[ x"]);
        assert_eq!(wrap("ab cd-efghij", 6), ["ab cd-", "efghij"]);
        assert_eq!(wrap("--x", 1), ["-", "-", "x"]);
    }
}
