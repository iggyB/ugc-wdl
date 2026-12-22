//! WDL values as the runner stores and reports them: Cromwell-style JSON
//! (miniwdl's `values_to_json`; for `values_from_json`, see
//! [`super::yaml_inputs`]), the paths values refer to, and a few of miniwdl's
//! string helpers.

use std::collections::BTreeSet;

use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::typed::InputDecl;
use ugc_wdl_lang::types::Type;
use ugc_wdl_lang::value::{Data, EvalErrorKind, Value};

use super::error::{RunError, SourcePos};
use super::fs::write_atomic;

/// miniwdl's `values_to_json(env, namespace)`: an object with a member per
/// binding, most recent first, with `namespace.` prefixed to the names that don't
/// start with `_`.
pub fn values_to_json(env: &Env, namespace: &str) -> Result<Json, RunError> {
    let prefix = if namespace.is_empty() || namespace.ends_with('.') {
        namespace.to_string()
    } else {
        format!("{namespace}.")
    };
    let mut members: Vec<(String, Json)> = Vec::new();
    for (name, v) in env.iter() {
        let key = if name.starts_with('_') {
            name.to_string()
        } else {
            format!("{prefix}{name}")
        };
        let j = v
            .to_json()
            .map_err(|e| RunError::from_eval(e, &unknown_pos()))?;
        match members.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = j,
            None => members.push((key, j)),
        }
    }
    Ok(Json::Object(members))
}

/// A position for errors whose document isn't known.
pub(crate) fn unknown_pos() -> SourcePos {
    SourcePos {
        uri: String::new(),
        abspath: String::new(),
        line: 0,
        column: 0,
    }
}

/// `json.dumps(j, indent=indent, sort_keys=True)`
pub fn dumps_sorted(j: &Json, indent: Option<usize>) -> String {
    sort_keys(j).dumps(indent)
}

/// The value with every object's members sorted by key.
pub fn sort_keys(j: &Json) -> Json {
    match j {
        Json::Array(items) => Json::Array(items.iter().map(sort_keys).collect()),
        Json::Object(members) => {
            let mut members: Vec<(String, Json)> = members
                .iter()
                .map(|(k, v)| (k.clone(), sort_keys(v)))
                .collect();
            members.sort_by(|a, b| a.0.cmp(&b.0));
            Json::Object(members)
        }
        _ => j.clone(),
    }
}

/// miniwdl's `write_values_json`: the values as sorted, indented JSON.
pub fn write_values_json(env: &Env, filename: &str, namespace: &str) -> Result<(), RunError> {
    let j = values_to_json(env, namespace)?;
    write_atomic(&dumps_sorted(&j, Some(2)), filename, "\n").map_err(|e| RunError::os(&e, filename))
}

/// The values a value holds directly (miniwdl's `Value.children`).
pub fn children(v: &Value) -> Vec<Value> {
    let parent = v.expr;
    match &v.data {
        Data::Array(a) => a.items.iter().map(|x| x.resolved(parent)).collect(),
        Data::Map(m) => m
            .entries
            .iter()
            .flat_map(|(k, x)| [k.resolved(parent), x.resolved(parent)])
            .collect(),
        Data::Pair(p) => vec![p.left.resolved(parent), p.right.resolved(parent)],
        Data::Struct(s) => s.members.iter().map(|(_, x)| x.resolved(parent)).collect(),
        _ => Vec::new(),
    }
}

/// The paths of all File and Directory values in `env`, directories with a
/// trailing `/` (miniwdl's `_fspaths`).
pub fn fspaths(env: &Env) -> BTreeSet<String> {
    fn collect(v: &Value, out: &mut BTreeSet<String>) {
        match &v.data {
            Data::File(p) => {
                out.insert(p.to_string());
            }
            Data::Directory(p) => {
                out.insert(format!("{}/", p.trim_end_matches('/')));
            }
            _ => {}
        }
        for ch in children(v) {
            collect(&ch, out);
        }
    }
    let mut out = BTreeSet::new();
    for (_, v) in env.iter() {
        collect(v, &mut out);
    }
    out
}

/// A function given a File or Directory path, and whether it's a Directory, that
/// returns the new path, or `None` for `None`.
pub type PathRewrite<'a> = dyn FnMut(&str, bool) -> Result<Option<String>, RunError> + 'a;

/// Rewrite each File and Directory in the environment (miniwdl's
/// `Value.rewrite_env_paths`), where `f` gets the value and returns the new path,
/// or `None` for `None`.
pub fn rewrite_env_paths(env: &Env, f: &mut PathRewrite) -> Result<Env, RunError> {
    let mut error: Option<RunError> = None;
    let mut out: Vec<(String, Value)> = Vec::new();
    for (name, v) in env.iter() {
        let rewritten = v.rewrite_paths(&mut |path, directory| match f(path, directory) {
            Ok(p) => Ok(p),
            Err(e) => {
                error = Some(e);
                Err(ugc_wdl_lang::value::EvalError::new(
                    EvalErrorKind::Runtime,
                    None,
                    "",
                ))
            }
        });
        match rewritten {
            Ok(v) => out.push((name.to_string(), v)),
            Err(e) => {
                return Err(error
                    .take()
                    .unwrap_or_else(|| RunError::from_eval(e, &unknown_pos())));
            }
        }
    }
    let mut ans = Bindings::new();
    for (name, v) in out.into_iter().rev() {
        ans = ans.bind(name, v);
    }
    Ok(ans)
}

/// Rewrite each File and Directory in a value, as [`rewrite_env_paths`] does.
pub fn rewrite_value_paths(v: &Value, f: &mut PathRewrite) -> Result<Value, RunError> {
    let env = Bindings::new().bind("_", v.clone());
    let env = rewrite_env_paths(&env, f)?;
    Ok(env.resolve("_").cloned().expect("bound"))
}

/// The input a key of the input file names (after removing `namespace.`), and
/// its type (in miniwdl's `values_from_json`).
pub(crate) fn input_for_key(
    key: &str,
    available: &[(String, InputDecl)],
    namespace: &str,
) -> Result<(String, Type), RunError> {
    let namespace = if !namespace.is_empty() && !namespace.ends_with('.') {
        format!("{namespace}.")
    } else {
        namespace.to_string()
    };
    let lookup = |name: &str| available.iter().find(|(n, _)| n == name).map(|(_, d)| d);
    let mut key2 = key;
    if !namespace.is_empty()
        && let Some(rest) = key.strip_prefix(namespace.as_str())
    {
        key2 = rest;
    }
    let mut key2 = key2.to_string();
    let mut ty: Option<Type> = lookup(&key2).map(input_type);
    if ty.is_none() {
        let parts: Vec<&str> = key2.split('.').collect();
        for word in ["requirements", "runtime"] {
            if let Some(idx) = parts.iter().position(|p| *p == word)
                && parts.len() > idx + 1
            {
                let mut base: Vec<String> = parts[..idx].iter().map(|s| s.to_string()).collect();
                base.push(format!("_{word}"));
                if lookup(&base.join(".")).is_some() {
                    ty = Some(Type::any());
                }
            }
        }
        if ty.is_none() && parts.len() == 3 && parts.iter().all(|p| !p.is_empty()) {
            // <call>.<subworkflow>.<input> from old Cromwell JSON
            let simplified = format!("{}.{}", parts[0], parts[2]);
            if let Some(d) = lookup(&simplified) {
                ty = Some(input_type(d));
                key2 = simplified;
            }
        }
    }
    match ty {
        Some(ty) => Ok((key2, ty)),
        None => Err(RunError::input(format!("unknown input/output: {key}"))),
    }
}

/// An input's type, treating one with a default as optional.
pub fn input_type(d: &InputDecl) -> Type {
    if d.default.is_some() {
        d.ty.with_optional(true)
    } else {
        d.ty.clone()
    }
}

/// miniwdl's `parse_byte_size`: `"2000"`, `"4G"`, `"1.5 TiB"` and so on.
pub fn parse_byte_size(s: &str) -> Option<i64> {
    const UNITS: [(&str, f64); 17] = [
        ("B", 1.0),
        ("K", 1e3),
        ("KB", 1e3),
        ("Ki", 1024.0),
        ("KiB", 1024.0),
        ("M", 1e6),
        ("MB", 1e6),
        ("Mi", 1048576.0),
        ("MiB", 1048576.0),
        ("G", 1e9),
        ("GB", 1e9),
        ("Gi", 1073741824.0),
        ("GiB", 1073741824.0),
        ("T", 1e12),
        ("TB", 1e12),
        ("Ti", 1099511627776.0),
        ("TiB", 1099511627776.0),
    ];
    let s = s.trim_matches(ugc_wdl_lang::py::is_space);
    let mut n: Option<f64> = None;
    let mut unit = "";
    for (i, c) in s.char_indices() {
        if ugc_wdl_lang::py::is_digit(c) || c == '.' {
            n = Some(ugc_wdl_lang::py::parse_float(&s[..i + c.len_utf8()]).ok()?);
            unit = s[i + c.len_utf8()..].trim_start_matches(ugc_wdl_lang::py::is_space);
        } else {
            break;
        }
    }
    let mut n = n?;
    if n != 0.0 && !unit.is_empty() {
        n *= UNITS.iter().find(|(u, _)| *u == unit)?.1;
    }
    if n < 0.0 {
        return None;
    }
    Some(n as i64)
}

/// miniwdl's `strip_leading_whitespace`: remove the whitespace common to the
/// start of each non-blank line.
pub fn strip_leading_whitespace(txt: &str) -> String {
    let is_space = ugc_wdl_lang::py::is_space;
    let mut to_strip: Option<usize> = None;
    for line in txt.split('\n') {
        let rest = line.trim_start_matches(is_space).chars().count();
        if rest > 0 {
            let c = line.chars().count() - rest;
            if to_strip.is_none_or(|t| t > c) {
                to_strip = Some(c);
            }
        }
    }
    let Some(n) = to_strip.filter(|n| *n > 0) else {
        return txt.to_string();
    };
    let lines: Vec<String> = txt
        .split('\n')
        .map(|line| {
            if line.trim_start_matches(is_space).is_empty() {
                line.to_string()
            } else {
                line.chars().skip(n).collect()
            }
        })
        .collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_sizes() {
        assert_eq!(parse_byte_size("2000"), Some(2000));
        assert_eq!(parse_byte_size("4G"), Some(4_000_000_000));
        assert_eq!(parse_byte_size(" 1.5 GiB "), Some(1_610_612_736));
        assert_eq!(parse_byte_size("0"), Some(0));
        assert_eq!(parse_byte_size("4 X"), None);
        assert_eq!(parse_byte_size("G"), None);
        assert_eq!(parse_byte_size("1.2.3G"), None);
    }

    #[test]
    fn json_output_is_namespaced_and_sorted() {
        let env: Env = Bindings::new()
            .bind("b", Value::int(1))
            .bind("_runtime", Value::string("x"))
            .bind("a", Value::array(Type::int(), vec![Value::int(2)]));
        let j = values_to_json(&env, "w").unwrap();
        assert_eq!(j.dumps(None), r#"{"w.a": [2], "_runtime": "x", "w.b": 1}"#);
        assert_eq!(
            dumps_sorted(&j, Some(2)),
            "{\n  \"_runtime\": \"x\",\n  \"w.a\": [\n    2\n  ],\n  \"w.b\": 1\n}"
        );
    }

    #[test]
    fn leading_whitespace() {
        assert_eq!(strip_leading_whitespace("  a\n\n    b\n  "), "a\n\n  b\n  ");
        assert_eq!(strip_leading_whitespace("a\n  b"), "a\n  b");
    }
}
