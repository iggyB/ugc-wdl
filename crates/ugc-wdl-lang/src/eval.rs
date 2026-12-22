//! Expression evaluation, ported from miniwdl's `Expr.eval` and the function
//! implementations of `WDL.StdLib`, with miniwdl's error messages.
//!
//! As in miniwdl, an error in evaluating an expression that isn't one of miniwdl's
//! own runtime errors (say, a division by zero) is reported as an `EvalError` at
//! the innermost expression being evaluated, and an error inside a function with a
//! fixed signature as "function evaluation failed" at the function call.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::ast::PlaceholderOption;
use crate::env::Bindings;
use crate::escapes::decode_escapes;
use crate::infer::ExprChecker;
use crate::json::Json;
use crate::typed::{Command, Expr, ExprKind, Placeholder, StringPart};
use crate::types::{Kind, Type};
use crate::value::{Data, EvalError, EvalErrorKind, Result, Value};
use crate::{Version, py, pyregex, stdlib};

/// Values by name.
pub type Env = Bindings<Value>;

/// How the standard library reaches files: miniwdl's `StdLib.Base` hooks, which
/// each runtime context overrides.
pub trait Files {
    /// The local path to read for a File or Directory value (directories end with
    /// `/`), for `read_*()` and `size()`.
    fn devirtualize(&self, path: &str) -> Result<String>;
    /// The File value for a file the standard library wrote in [`Files::write_dir`].
    fn virtualize(&self, path: &str) -> Result<String>;
    /// Resolve a path relative to the WDL source, for comparisons and map lookups.
    fn resolve_source_relative(&self, path: &str) -> Result<String>;
    /// Where `write_*()` create files.
    fn write_dir(&self) -> PathBuf;
    /// The File value of `stdout()`, which only task outputs can call.
    fn stdout(&self) -> Result<String> {
        Err(python("function not available: stdout"))
    }
    /// The File value of `stderr()`, which only task outputs can call.
    fn stderr(&self) -> Result<String> {
        Err(python("function not available: stderr"))
    }
    /// The File values `glob(pattern)` matches, which only task outputs can call.
    fn glob(&self, pattern: &str) -> Result<Vec<String>> {
        let _ = pattern;
        Err(python("function not available: glob"))
    }
    /// The directory `join_paths()` resolves a relative result against: the
    /// task's working directory, or for a workflow the WDL source's directory.
    fn join_paths_directory(&self) -> Result<String> {
        Err(python(
            "join_paths() relative path resolution requires runtime context",
        ))
    }
}

/// Files as miniwdl's `eval` command sees them: paths are used as given, and
/// `write_*()` write to `$TMPDIR` (or `/tmp`).
pub struct PlainFiles;

impl Files for PlainFiles {
    fn devirtualize(&self, path: &str) -> Result<String> {
        Ok(path.to_string())
    }
    fn virtualize(&self, path: &str) -> Result<String> {
        Ok(path.to_string())
    }
    fn resolve_source_relative(&self, path: &str) -> Result<String> {
        Ok(path.to_string())
    }
    fn write_dir(&self) -> PathBuf {
        std::env::var_os("TMPDIR")
            .filter(|d| !d.is_empty())
            .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
    }
}

/// Evaluates expressions of one WDL version.
pub struct Evaluator<'a> {
    pub version: Version,
    pub files: &'a dyn Files,
    /// Whether `stdout()`, `stderr()` and `glob()` are available (task outputs).
    pub task_outputs: bool,
    /// For task commands, the check each placeholder's text must pass
    /// (`[task_runtime] placeholder_regex`).
    pub placeholder_check: Option<&'a dyn Fn(&str) -> bool>,
    /// Whether the expressions were type-checked with quantifier checks, for the
    /// functions whose types miniwdl infers again when evaluating them.
    pub check_quant: bool,
}

/// A piece of an interpolated string: text, or (from a placeholder option that's
/// a number) a Python object of the named class that isn't text.
enum Piece {
    Str(String),
    Other(&'static str),
}

fn python(message: impl Into<String>) -> EvalError {
    EvalError::python(message)
}

impl Evaluator<'_> {
    pub fn new(version: Version, files: &dyn Files) -> Evaluator<'_> {
        Evaluator {
            version,
            files,
            task_outputs: false,
            placeholder_check: None,
            check_quant: true,
        }
    }

    /// Evaluate a task command (miniwdl's `TaskCommand.eval`): the text between
    /// placeholders is used as written, without decoding escapes, and with
    /// `dedent` the common leading whitespace of its lines is removed first.
    pub fn eval_command(&self, command: &Command, env: &Env, dedent: bool) -> Result<String> {
        let parts = if dedent {
            dedent_parts(&command.parts)
        } else {
            command.parts.clone()
        };
        let mut out = String::new();
        for (i, part) in parts.iter().enumerate() {
            match part {
                StringPart::Text(t) => out.push_str(t),
                StringPart::Placeholder(p) => match self.placeholder(p, env)? {
                    Piece::Str(s) => out.push_str(&s),
                    Piece::Other(class) => {
                        return Err(python(format!(
                            "sequence item {i}: expected str instance, {class} found"
                        )));
                    }
                },
            }
        }
        Ok(out)
    }

    /// Evaluate `e` in `env` (miniwdl's `Expr.eval`).
    pub fn eval(&self, e: &Expr, env: &Env) -> Result<Value> {
        match self.eval_inner(e, env) {
            Ok(v) => Ok(v.with_expr(Some(e.pos))),
            Err(err) if err.is_runtime() => Err(err),
            Err(err) => Err(EvalError::eval(e.pos, err.message)),
        }
    }

    fn eval_inner(&self, e: &Expr, env: &Env) -> Result<Value> {
        match &e.kind {
            ExprKind::Boolean(b) => Ok(Value::boolean(*b)),
            ExprKind::Int(i) => Ok(Value::int(*i)),
            ExprKind::Float(x) => Ok(Value::float(*x)),
            ExprKind::Null => Ok(Value::null()),
            ExprKind::String(lit) => {
                let multiline;
                let parts = match lit.multiline {
                    true => {
                        multiline = multiline_parts(&lit.parts);
                        &multiline
                    }
                    false => &lit.parts,
                };
                let mut pieces = Vec::with_capacity(parts.len());
                for part in parts {
                    pieces.push(match part {
                        StringPart::Text(t) => match decode_escapes(t) {
                            Some(text) => Piece::Str(text),
                            // The parser has checked the escapes as they're
                            // written, but a multi-line string loses the spaces
                            // at its end, which can leave a backslash with
                            // nothing after it. (miniwdl's EvalError has the
                            // string's position for its message.)
                            None => {
                                return Err(EvalError::eval(
                                    e.pos,
                                    "the string ends with an unfinished escape",
                                ));
                            }
                        },
                        StringPart::Placeholder(p) => self.placeholder(p, env)?,
                    });
                }
                // Python joins the parts, with the opening quote as item 0 (but
                // not for a multi-line string)
                let first = usize::from(!lit.multiline);
                let mut out = String::new();
                for (i, piece) in pieces.iter().enumerate() {
                    match piece {
                        Piece::Str(s) => out.push_str(s),
                        Piece::Other(class) => {
                            return Err(python(format!(
                                "sequence item {}: expected str instance, {class} found",
                                i + first
                            )));
                        }
                    }
                }
                Ok(Value::string(out))
            }
            ExprKind::Array(items) => {
                let item_type = e.ty.item().cloned().unwrap_or_else(Type::any);
                let items = items
                    .iter()
                    .map(|item| self.eval(item, env)?.coerce(&item_type))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Value::array(item_type, items))
            }
            ExprKind::Pair(l, r) => {
                let lv = self.eval(l, env)?;
                let rv = self.eval(r, env)?;
                Ok(Value::pair(l.ty.clone(), r.ty.clone(), lv, rv))
            }
            ExprKind::Map(items) => {
                let (key_type, value_type) = match &e.ty.kind {
                    Kind::Map { key, value, .. } => ((**key).clone(), (**value).clone()),
                    _ => (Type::any(), Type::any()),
                };
                let mut keys = HashSet::new();
                let mut entries = Vec::with_capacity(items.len());
                for (k, v) in items {
                    let ek = self.eval(k, env)?;
                    if !keys.insert(ek.py_str()) {
                        return Err(EvalError::eval(e.pos, "duplicate keys in Map literal"));
                    }
                    entries.push((ek, self.eval(v, env)?));
                }
                Ok(Value::map(key_type, value_type, entries))
            }
            ExprKind::Struct { members, .. } => {
                let def = match &e.ty.kind {
                    Kind::Struct { def, .. } => Some(def),
                    _ => None,
                };
                let mut values = Vec::with_capacity(members.len());
                for (k, v) in members {
                    let mut value = self.eval(v, env)?;
                    if let Some(t) = def.and_then(|d| d.member(k)) {
                        value = value.coerce(t)?;
                    }
                    values.push((k.clone(), value));
                }
                Ok(Value::structure(e.ty.clone(), values, vec![]))
            }
            ExprKind::IfThenElse(c, a, b) => {
                if self.boolean(c, env)? {
                    self.eval(a, env)
                } else {
                    self.eval(b, env)
                }
            }
            ExprKind::Apply { function, args } => self.apply(e, function, args, env),
            ExprKind::Ident { name, .. } => env.resolve(name).cloned().ok_or_else(|| {
                // a KeyError
                python(py::repr(name))
            }),
            ExprKind::Get { base, member } => {
                let v = self.eval(base, env)?;
                match &v.data {
                    Data::Pair(p) => Ok(if member == "left" {
                        p.left.resolved(v.expr)
                    } else {
                        p.right.resolved(v.expr)
                    }),
                    Data::Struct(s) => s
                        .member(member)
                        .map(|m| m.resolved(v.expr))
                        .ok_or_else(|| python(py::repr(member))),
                    // a NotImplementedError
                    _ => Err(python("")),
                }
            }
        }
    }

    /// Evaluate a condition (miniwdl's `.expect(Type.Boolean()).value`).
    fn boolean(&self, e: &Expr, env: &Env) -> Result<bool> {
        let v = self.eval(e, env)?.coerce(&Type::boolean())?;
        match v.data {
            Data::Boolean(b) => Ok(b),
            _ => Err(python("")),
        }
    }

    /// A placeholder in a string, evaluated as the expression it is in miniwdl.
    fn placeholder(&self, p: &Placeholder, env: &Env) -> Result<Piece> {
        let ans = self.placeholder_inner(p, env).and_then(|piece| {
            let Some(check) = self.placeholder_check else {
                return Ok(piece);
            };
            match &piece {
                Piece::Str(s) if !check(s) => Err(EvalError::input(
                    "Task command placeholder value forbidden by configuration [task_runtime] placeholder_regex",
                )),
                Piece::Str(_) => Ok(piece),
                Piece::Other(class) => Err(python(format!(
                    "expected string or bytes-like object, got '{class}'"
                ))),
            }
        });
        match ans {
            Err(err) if !err.is_runtime() => Err(EvalError::eval(p.pos, err.message)),
            other => other,
        }
    }

    fn placeholder_inner(&self, p: &Placeholder, env: &Env) -> Result<Piece> {
        let v = self.eval(&p.expr, env)?;
        let option = |name: &str| p.options.iter().find(|(k, _)| k == name).map(|(_, v)| v);
        let piece = |o: &PlaceholderOption| match o {
            PlaceholderOption::String(s) => Piece::Str(s.clone()),
            PlaceholderOption::Int(_) => Piece::Other("Int"),
            PlaceholderOption::Float(_) => Piece::Other("Float"),
        };
        Ok(match &v.data {
            Data::Null => option("default").map_or(Piece::Str(String::new()), piece),
            Data::String(s) | Data::File(s) | Data::Directory(s) => Piece::Str(s.to_string()),
            Data::Array(a) => {
                let sep = match option("sep") {
                    Some(PlaceholderOption::String(s)) => s,
                    Some(PlaceholderOption::Int(_)) => {
                        return Err(python("'Int' object has no attribute 'join'"));
                    }
                    Some(PlaceholderOption::Float(_)) => {
                        return Err(python("'Float' object has no attribute 'join'"));
                    }
                    // a KeyError
                    None => return Err(python("'sep'")),
                };
                let mut out = String::new();
                for (i, item) in a.items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(sep);
                    }
                    let s = item.coerce_in(&Type::string(), v.expr)?;
                    out.push_str(s.as_str().unwrap_or_default());
                }
                Piece::Str(out)
            }
            Data::Boolean(true) if option("true").is_some() => piece(option("true").unwrap()),
            Data::Boolean(false) if option("false").is_some() => piece(option("false").unwrap()),
            _ => Piece::Str(v.py_str()),
        })
    }

    fn apply(&self, e: &Expr, function: &str, args: &[Expr], env: &Env) -> Result<Value> {
        if matches!(function, "_land" | "_lor") {
            let lhs = self.boolean(&args[0], env)?;
            return match (function, lhs) {
                ("_land", false) => Ok(Value::boolean(false)),
                ("_lor", true) => Ok(Value::boolean(true)),
                _ => self.eval(&args[1], env)?.coerce(&Type::boolean()),
            };
        }
        let values = args
            .iter()
            .map(|a| self.eval(a, env))
            .collect::<Result<Vec<_>>>()?;
        if let Some((arg_types, ret)) =
            stdlib::static_signature(function, self.version, self.task_outputs)
        {
            // miniwdl's StaticFunction
            let values = values
                .iter()
                .zip(&arg_types)
                .map(|(v, t)| v.coerce(t))
                .collect::<Result<Vec<_>>>()?;
            let ans = self.call_static(function, &values).map_err(|err| {
                let mut msg = "function evaluation failed".to_string();
                if !err.message.is_empty() {
                    msg += ", ";
                    msg += &err.message;
                }
                EvalError::eval(e.pos, msg)
            })?;
            return ans.coerce(&ret);
        }
        self.call_eager(e, function, args, values)
    }

    /// The implementations of miniwdl's functions with fixed signatures, given
    /// arguments coerced to those types.
    fn call_static(&self, function: &str, v: &[Value]) -> Result<Value> {
        let s = |i: usize| v[i].as_str().unwrap_or_default();
        let float = |i: usize| match v[i].data {
            Data::Float(x) => x,
            _ => f64::NAN,
        };
        let int = |i: usize| match v[i].data {
            Data::Int(n) => n,
            _ => 0,
        };
        Ok(match function {
            "_negate" => Value::boolean(!matches!(v[0].data, Data::Boolean(true))),
            "_rem" => Value::int(py::floor_mod(int(0), int(1)).map_err(python)?),
            "floor" => Value::int(py::float_to_int(float(0).floor()).map_err(python)?),
            "ceil" => Value::int(py::float_to_int(float(0).ceil()).map_err(python)?),
            "round" => {
                // round_half_up() goes through Python's Decimal
                let x = float(0);
                if x.is_nan() {
                    return Err(python("cannot convert NaN to integer"));
                }
                if x.is_infinite() {
                    return Err(python("cannot convert Infinity to integer"));
                }
                Value::int(py::float_to_int(x.round()).map_err(python)?)
            }
            "sub" => Value::string(pyregex::sub(s(0), s(1), s(2)).map_err(python)?),
            "find" => match pyregex::search(s(0), s(1)).map_err(python)? {
                Some(m) => Value::string(m),
                None => Value::null(),
            },
            "matches" => Value::boolean(pyregex::search(s(0), s(1)).map_err(python)?.is_some()),
            "basename" => {
                let mut path = s(0);
                if let Some(suffix) = v.get(1).and_then(Value::as_str)
                    && !suffix.is_empty() {
                        path = path.strip_suffix(suffix).unwrap_or(path);
                    }
                Value::string(path.rsplit('/').next().unwrap_or_default())
            }
            "defined" => Value::boolean(!v[0].is_null()),
            "stdout" => Value::file(&self.files.stdout()?)?,
            "stderr" => Value::file(&self.files.stderr()?)?,
            "glob" => {
                let files = self
                    .files
                    .glob(s(0))?
                    .iter()
                    .map(|f| Value::file(f))
                    .collect::<Result<Vec<_>>>()?;
                Value::array(Type::file(), files)
            }
            "sep" => {
                let items = match &v[1].data {
                    Data::Array(a) => a
                        .items
                        .iter()
                        .map(|i| i.as_str().unwrap_or_default())
                        .collect::<Vec<_>>(),
                    _ => vec![],
                };
                Value::string(items.join(s(0)))
            }
            "write_lines" => self.write(|out| {
                if let Data::Array(a) = &v[0].data {
                    for item in &a.items {
                        let line = item.coerce_in(&Type::string(), v[0].expr)?;
                        out.extend_from_slice(line.as_str().unwrap_or_default().as_bytes());
                        out.push(b'\n');
                    }
                }
                Ok(())
            })?,
            "write_map" => self.write(|out| {
                if let Data::Map(m) = &v[0].data {
                    for (k, val) in &m.entries {
                        let k = k.coerce_in(&Type::string(), v[0].expr)?;
                        let val = val.coerce_in(&Type::string(), v[0].expr)?;
                        let (k, val) = (k.as_str().unwrap_or_default(), val.as_str().unwrap_or_default());
                        if k.contains(['\n', '\t']) || val.contains(['\n', '\t']) {
                            return Err(python(
                                "write_map(): keys & values must not contain tab or newline characters",
                            ));
                        }
                        out.extend_from_slice(format!("{k}\t{val}\n").as_bytes());
                    }
                }
                Ok(())
            })?,
            "write_json" => self.write(|out| {
                out.extend_from_slice(v[0].to_json()?.dumps(None).as_bytes());
                Ok(())
            })?,
            "read_int" => Value::int(py::parse_int(&self.read(&v[0])?).map_err(python)?),
            "read_float" => Value::float(py::parse_float(&self.read(&v[0])?).map_err(python)?),
            "read_boolean" => {
                let text = self.read(&v[0])?;
                match py::strip(&text).to_lowercase().as_str() {
                    "true" => Value::boolean(true),
                    "false" => Value::boolean(false),
                    _ => {
                        return Err(EvalError::input(
                            "read_boolean(): file content is not \"true\" or \"false\"",
                        ));
                    }
                }
            }
            "read_string" => {
                let text = self.read(&v[0])?;
                Value::string(text.strip_suffix('\n').unwrap_or(&text))
            }
            "read_lines" => {
                let lines = parse_lines(&self.read(&v[0])?)
                    .into_iter()
                    .map(Value::string)
                    .collect();
                Value::array(Type::string(), lines)
            }
            "read_map" => {
                let mut keys = HashSet::new();
                let mut entries = Vec::new();
                for line in parse_lines(&self.read(&v[0])?) {
                    let fields: Vec<&str> = line.split('\t').collect();
                    if fields.len() != 2 {
                        return Err(EvalError::input("read_map(): each line must have two fields"));
                    }
                    if !keys.insert(fields[0].to_string()) {
                        return Err(EvalError::input("read_map(): duplicate key"));
                    }
                    entries.push((Value::string(fields[0]), Value::string(fields[1])));
                }
                Value::map(Type::string(), Type::string(), entries)
            }
            "read_json" => {
                let j = Json::loads(&self.read(&v[0])?).map_err(python)?;
                Value::infer_from_json(&j)
            }
            "read_object" => {
                let mut objects = parse_objects(&self.read(&v[0])?, true, None, "read_objects", "")?;
                if objects.len() != 1 {
                    return Err(EvalError::input(
                        "read_object(): file must have exactly one object",
                    ));
                }
                objects.pop().unwrap()
            }
            "read_objects" => {
                let objects = parse_objects(&self.read(&v[0])?, true, None, "read_objects", "")?;
                Value::array(Type::map(Type::string(), Type::string()), objects)
            }
            _ => return Err(python(format!("function not available: {function}"))),
        })
    }

    /// The functions miniwdl implements with custom type rules, given their
    /// evaluated arguments.
    fn call_eager(&self, e: &Expr, function: &str, args: &[Expr], v: Vec<Value>) -> Result<Value> {
        let here = |msg: &str| EvalError::eval(e.pos, msg);
        match function {
            "_at" => self.at(args, &v[0], &v[1]),
            "_add" | "_interpolation_add" | "_sub" | "_mul" | "_div" | "min" | "max" => {
                if function == "_interpolation_add" && v.iter().any(Value::is_null) {
                    return Ok(Value::null());
                }
                if matches!(function, "_add" | "_interpolation_add") && e.ty.is_string() {
                    let l = v[0].coerce(&Type::string())?;
                    let r = v[1].coerce(&Type::string())?;
                    return Ok(Value::string(format!(
                        "{}{}",
                        l.as_str().unwrap_or_default(),
                        r.as_str().unwrap_or_default()
                    )));
                }
                arithmetic(function, &e.ty, &v[0], &v[1])
            }
            "_eqeq" | "_neq" => {
                let (lt, rt) = (&args[0].ty, &args[1].ty);
                let (mut l, mut r) = (v[0].clone(), v[1].clone());
                let path = |t: &Type| matches!(t.kind, Kind::File | Kind::Directory);
                if path(lt) && rt.coerces(lt, true) {
                    l = self.source_relative(&l, lt)?;
                    r = self.source_relative(&r, lt)?;
                } else if path(rt) && lt.coerces(rt, true) {
                    l = self.source_relative(&l, rt)?;
                    r = self.source_relative(&r, rt)?;
                }
                let eq = l.py_eq(&r)?;
                Ok(Value::boolean(eq != (function == "_neq")))
            }
            "_lt" | "_lte" | "_gt" | "_gte" => compare(function, &v[0], &v[1]).map(Value::boolean),
            "_pow" => {
                let l = v[0].coerce(&e.ty)?;
                let r = v[1].coerce(&e.ty)?;
                match (&l.data, &r.data) {
                    (Data::Int(_), Data::Int(b)) if *b < 0 => {
                        Err(here("integer exponentiation with negative exponent"))
                    }
                    (Data::Int(a), Data::Int(b)) => {
                        Ok(Value::int(py::int_pow(*a, *b).map_err(python)?))
                    }
                    (Data::Float(a), Data::Float(b)) => match py::float_pow(*a, *b) {
                        Ok(Some(x)) => Ok(Value::float(x)),
                        Ok(None) => Err(here("exponentiation result is not a real Float")),
                        Err(msg) => Err(python(msg)),
                    },
                    _ => Err(python("")),
                }
            }
            "length" => match &v[0].data {
                Data::Array(a) => Ok(Value::int(a.items.len() as i64)),
                Data::Map(m) => Ok(Value::int(m.entries.len() as i64)),
                Data::String(s) | Data::File(s) | Data::Directory(s) => {
                    Ok(Value::int(s.chars().count() as i64))
                }
                Data::Struct(s) if matches!(s.ty.kind, Kind::Object { .. }) => {
                    Ok(Value::int(s.members.len() as i64))
                }
                _ => Err(here(&format!(
                    "length() requires an Array, Map, Object, or String; got {} instead",
                    v[0].ty()
                ))),
            },
            "range" => {
                let n = v[0].coerce(&Type::int())?;
                let Data::Int(n) = n.data else {
                    return Err(python(""));
                };
                if n < 0 {
                    return Err(here("range() got negative argument"));
                }
                // (asked for at once, so that too many is an error here rather
                // than the allocator ending the process)
                let mut items = Vec::new();
                let room = usize::try_from(n)
                    .ok()
                    .and_then(|n| items.try_reserve_exact(n).ok());
                if room.is_none() {
                    return Err(here("range() can't make an array that long"));
                }
                items.extend((0..n).map(Value::int));
                Ok(Value::array(Type::int(), items))
            }
            "prefix" | "suffix" => {
                let fix = v[0].coerce(&Type::string())?;
                let fix = fix.as_str().unwrap_or_default();
                let items = py_items(&v[1])?
                    .into_iter()
                    .map(|item| {
                        let s = item.coerce(&Type::string())?;
                        let s = s.as_str().unwrap_or_default();
                        Ok(Value::string(if function == "prefix" {
                            format!("{fix}{s}")
                        } else {
                            format!("{s}{fix}")
                        }))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Value::array(Type::string(), items))
            }
            "quote" | "squote" => {
                let q = if function == "quote" { '"' } else { '\'' };
                let items = py_items(&v[0])?
                    .into_iter()
                    .map(|item| {
                        let s = item.coerce(&Type::string())?;
                        Ok(Value::string(format!(
                            "{q}{}{q}",
                            s.as_str().unwrap_or_default()
                        )))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Value::array(Type::string(), items))
            }
            "size" => self.size(e, args, &v),
            "select_first" => {
                // miniwdl infers the type again, which with a default can come out
                // differently now: unify() changes object types in place
                let ty = match args.len() {
                    2 => {
                        let ck = ExprChecker::new(self.version, self.check_quant);
                        stdlib::infer_apply(&ck, function, args, e.pos)
                            .map_err(|err| here(&err.message))?
                    }
                    _ => e.ty.clone(),
                };
                let arr = v[0].coerce(&Type::array(Type::any()))?;
                if let Data::Array(a) = &arr.data
                    && let Some(item) = a.items.iter().find(|i| !i.is_null())
                {
                    return item.resolved(arr.expr).coerce(&ty);
                }
                if let Some(default) = v.get(1) {
                    return default.coerce(&ty);
                }
                Err(here(
                    "select_first() given empty or all-null array; prevent this or append a default value",
                ))
            }
            "select_all" => {
                let arr = v[0].coerce(&Type::array(Type::any()))?;
                let Data::Array(a) = &arr.data else {
                    return Err(python(""));
                };
                let items = a
                    .items
                    .iter()
                    .filter(|i| !i.is_null())
                    .map(|i| i.resolved(arr.expr))
                    .collect();
                Ok(Value::array(a.item_type.with_optional(false), items))
            }
            "zip" | "cross" => {
                let Kind::Array { item, .. } = &e.ty.kind else {
                    return Err(python(""));
                };
                let Kind::Pair { left, right } = &item.kind else {
                    return Err(python(""));
                };
                let lhs = items_of(&v[0].coerce(&Type::array((**left).clone()))?)?;
                let rhs = items_of(&v[1].coerce(&Type::array((**right).clone()))?)?;
                let pair = |l: &Value, r: &Value| {
                    Value::pair((**left).clone(), (**right).clone(), l.clone(), r.clone())
                };
                let pairs = if function == "zip" {
                    if lhs.len() != rhs.len() {
                        return Err(here("zip(): input arrays must have equal length"));
                    }
                    lhs.iter().zip(&rhs).map(|(l, r)| pair(l, r)).collect()
                } else {
                    lhs.iter()
                        .flat_map(|l| rhs.iter().map(move |r| (l, r)))
                        .map(|(l, r)| pair(l, r))
                        .collect()
                };
                Ok(Value::array((**item).clone(), pairs))
            }
            "unzip" => {
                let Kind::Pair { left, right } = &e.ty.kind else {
                    return Err(python(""));
                };
                let (Some(lt), Some(rt)) = (left.item(), right.item()) else {
                    return Err(python(""));
                };
                let Data::Array(_) = &v[0].data else {
                    return Err(python(""));
                };
                let (mut lefts, mut rights) = (Vec::new(), Vec::new());
                for p in items_of(&v[0])? {
                    match &p.data {
                        Data::Pair(pair) => {
                            lefts.push(pair.left.resolved(p.expr));
                            rights.push(pair.right.resolved(p.expr));
                        }
                        Data::Null => return Err(python("'NoneType' object is not subscriptable")),
                        _ => return Err(python("")),
                    }
                }
                Ok(Value::pair(
                    (**left).clone(),
                    (**right).clone(),
                    Value::array(lt.clone(), lefts),
                    Value::array(rt.clone(), rights),
                ))
            }
            "flatten" => {
                let item_type = e.ty.item().cloned().unwrap_or_else(Type::any);
                let rows = v[0].coerce(&Type::array(e.ty.clone()))?;
                let mut items = Vec::new();
                for row in items_of(&rows)? {
                    match &row.data {
                        Data::Array(_) => items.extend(items_of(&row)?),
                        _ => return Err(python(not_iterable(&row))),
                    }
                }
                Ok(Value::array(item_type, items))
            }
            "transpose" => {
                let (Some(row_type), Some(item_type)) =
                    (e.ty.item(), e.ty.item().and_then(Type::item))
                else {
                    return Err(python(""));
                };
                let mat = v[0].coerce(&e.ty)?;
                let mut columns: Vec<Vec<Value>> = Vec::new();
                let mut n = None;
                for row in items_of(&mat)? {
                    let Data::Array(_) = &row.data else {
                        return Err(python(""));
                    };
                    let items = items_of(&row)?;
                    if n.is_none() {
                        n = Some(items.len());
                        columns = vec![Vec::new(); items.len()];
                    }
                    if Some(items.len()) != n {
                        return Err(here("transpose(): ragged input matrix"));
                    }
                    for (i, item) in items.into_iter().enumerate() {
                        columns[i].push(item);
                    }
                }
                let columns = columns
                    .into_iter()
                    .map(|c| Value::array(item_type.clone(), c))
                    .collect();
                Ok(Value::array(row_type.clone(), columns))
            }
            "keys" => match &v[0].data {
                Data::Map(m) => {
                    let keys = m
                        .entries
                        .iter()
                        .map(|(k, _)| k.resolved(v[0].expr).coerce(&m.key_type))
                        .collect::<Result<Vec<_>>>()?;
                    Ok(Value::array(m.key_type.clone(), keys).with_expr(Some(e.pos)))
                }
                Data::Struct(s) => {
                    let names: Vec<Value> = match &s.ty.kind {
                        Kind::Struct { def, .. } if !def.members.is_empty() => def
                            .members
                            .iter()
                            .map(|(k, _)| Value::string(k.as_str()))
                            .collect(),
                        _ => s
                            .members
                            .iter()
                            .map(|(k, _)| Value::string(k.as_str()))
                            .collect(),
                    };
                    Ok(Value::array(Type::string(), names).with_expr(Some(e.pos)))
                }
                _ => Err(here(&format!(
                    "keys() requires a Map, Struct, or Object; got {} instead",
                    v[0].ty()
                ))),
            },
            "as_pairs" => {
                let Data::Map(m) = &v[0].data else {
                    return Err(python(""));
                };
                let pair_type = Type::pair(m.key_type.clone(), m.value_type.clone());
                let pairs = m
                    .entries
                    .iter()
                    .map(|(k, val)| {
                        Value::pair(
                            m.key_type.clone(),
                            m.value_type.clone(),
                            k.resolved(v[0].expr),
                            val.resolved(v[0].expr),
                        )
                    })
                    .collect();
                Value::array(pair_type, pairs)
                    .with_expr(Some(e.pos))
                    .coerce(&e.ty)
            }
            "collect_by_key" => self.collect_by_key(e, &v[0]),
            "as_map" => {
                let collected = self.collect_by_key(e, &v[0])?;
                let Data::Map(m) = &collected.data else {
                    return Err(python(""));
                };
                let item_type = m.value_type.item().cloned().unwrap_or_else(Type::any);
                let mut entries = Vec::with_capacity(m.entries.len());
                for (k, vs) in &m.entries {
                    let items = items_of(vs)?;
                    if items.len() > 1 {
                        return Err(here(&format!(
                            "duplicate keys supplied to as_map(): {}",
                            k.py_str()
                        )));
                    }
                    let first = items.into_iter().next().ok_or_else(|| python(""))?;
                    entries.push((k.clone(), first));
                }
                Ok(Value::map(m.key_type.clone(), item_type, entries).with_expr(Some(e.pos)))
            }
            "write_tsv" => self.write_tsv(e, args, &v),
            "read_tsv" => {
                let file = v[0].coerce(&Type::file())?;
                let contents = self.read(&file)?;
                if v.len() == 1 {
                    let rows = parse_lines(&contents)
                        .into_iter()
                        .map(|line| {
                            Value::array(
                                Type::string(),
                                line.split('\t').map(Value::string).collect(),
                            )
                        })
                        .collect();
                    return Ok(Value::array(Type::array(Type::string()), rows));
                }
                let header = v[1].coerce(&Type::boolean())?;
                let keys = match v.get(2) {
                    Some(keys) => Some(strings(keys, false)?),
                    None => None,
                };
                let header = matches!(header.data, Data::Boolean(true)) || keys.is_none();
                let filename = file.as_str().unwrap_or_default();
                let objects = parse_objects(&contents, header, keys, "read_tsv", filename)?;
                Ok(Value::array(
                    Type::map(Type::string(), Type::string()),
                    objects,
                ))
            }
            "values" => {
                let Data::Map(m) = &v[0].data else {
                    return Err(python(""));
                };
                let values = m
                    .entries
                    .iter()
                    .map(|(_, val)| val.resolved(v[0].expr).coerce(&m.value_type))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Value::array(m.value_type.clone(), values).with_expr(Some(e.pos)))
            }
            "chunk" => {
                let Some(item_type) = e.ty.item().and_then(Type::item) else {
                    return Err(python(""));
                };
                let n = v[1].coerce(&Type::int())?;
                let Data::Int(n) = n.data else {
                    return Err(python(""));
                };
                if n <= 0 {
                    return Err(here("chunk() size must be greater than zero"));
                }
                let items = items_of(&v[0].coerce(&Type::array(item_type.clone()))?)?;
                let chunks = items
                    .chunks(usize::try_from(n).unwrap_or(usize::MAX))
                    .map(|c| Value::array(item_type.clone(), c.to_vec()))
                    .collect();
                Ok(Value::array(
                    e.ty.item().cloned().unwrap_or_else(Type::any),
                    chunks,
                ))
            }
            "contains" => {
                let Data::Array(_) = &v[0].data else {
                    return Err(python(""));
                };
                let mut elem = v[1].clone();
                if let Some(item) = args[0].ty.item()
                    && matches!(item.kind, Kind::File | Kind::Directory)
                {
                    elem = self.source_relative(&elem, item)?;
                }
                for item in items_of(&v[0])? {
                    if elem.py_eq(&item)? {
                        return Ok(Value::boolean(true));
                    }
                }
                Ok(Value::boolean(false))
            }
            "contains_key" => self.contains_key(e, args, &v[0], &v[1]),
            "join_paths" => {
                let mut parts = Vec::new();
                if v.len() == 1 {
                    parts = strings(&v[0], true)?;
                } else {
                    let dir = v[0].coerce(&Type::new(Kind::Directory))?;
                    parts.push(dir.as_str().unwrap_or_default().to_string());
                    match &v[1].data {
                        Data::Array(_) => parts.extend(strings(&v[1], true)?),
                        _ => {
                            let path = v[1].coerce(&Type::string())?;
                            parts.push(path.as_str().unwrap_or_default().to_string());
                        }
                    }
                }
                if parts.iter().skip(1).any(|p| p.starts_with('/')) {
                    return Err(here("join_paths(): only the first path may be absolute"));
                }
                let joined = parts
                    .iter()
                    .skip(1)
                    .fold(parts[0].clone(), |a, b| py::join(&a, b));
                let mut ans = py::normpath(&joined);
                if !ans.starts_with('/') {
                    ans = py::normpath(&py::join(&self.files.join_paths_directory()?, &ans));
                }
                Ok(Value::string(ans))
            }
            _ => Err(python(format!("function not available: {function}"))),
        }
    }

    /// `contains_key()` of a map, struct or object, with a key or a key path.
    fn contains_key(&self, e: &Expr, args: &[Expr], coll: &Value, key: &Value) -> Result<Value> {
        if let Data::Array(_) = &key.data {
            // a path of keys into nested maps, structs and objects
            let path = items_of(key)?;
            if path.is_empty() {
                return Ok(Value::boolean(false));
            }
            let mut current = coll.clone();
            for (i, k) in path.iter().enumerate() {
                let k = k.coerce(&Type::string())?;
                let k = k.as_str().unwrap_or_default();
                let next = match &current.data {
                    Data::Map(m) => {
                        let mut found = None;
                        for (mk, mv) in &m.entries {
                            let mk = mk.coerce_in(&Type::string(), current.expr)?;
                            if mk.as_str() == Some(k) {
                                found = Some(mv.resolved(current.expr));
                                break;
                            }
                        }
                        found
                    }
                    Data::Struct(s) => s.member(k).map(|m| m.resolved(current.expr)),
                    _ => None,
                };
                match next {
                    // a null value is present at the end of the path, but can't be
                    // looked into
                    Some(next) if !next.is_null() || i + 1 == path.len() => current = next,
                    _ => return Ok(Value::boolean(false)),
                }
            }
            return Ok(Value::boolean(true));
        }
        match &coll.data {
            Data::Map(m) => {
                let mut key = key.clone();
                if let Kind::Map { key: key_type, .. } = &args[0].ty.kind {
                    key = self.source_relative(&key, key_type)?;
                }
                for (k, _) in &m.entries {
                    if key.py_eq(k)? {
                        return Ok(Value::boolean(true));
                    }
                }
                Ok(Value::boolean(false))
            }
            Data::Struct(s) => {
                let k = key.coerce(&Type::string())?;
                Ok(Value::boolean(
                    s.member(k.as_str().unwrap_or_default()).is_some(),
                ))
            }
            _ => Err(EvalError::eval(
                e.pos,
                format!(
                    "contains_key() requires a Map, Struct, or Object; got {} instead",
                    coll.ty()
                ),
            )),
        }
    }

    /// `write_tsv()` of an array of string arrays or of structs, with WDL 1.2's
    /// optional header (miniwdl's `_WriteTsv`).
    fn write_tsv(&self, e: &Expr, args: &[Expr], v: &[Value]) -> Result<Value> {
        let Data::Array(a) = &v[0].data else {
            return Err(python(""));
        };
        let is_struct = matches!(
            args[0].ty.item().map(|t| &t.kind),
            Some(Kind::Struct { .. })
        );
        let line = |row: &[Value], parent| -> Result<String> {
            let mut fields = Vec::with_capacity(row.len());
            for part in row {
                let s = part.coerce_in(&Type::string(), parent)?;
                fields.push(s.as_str().unwrap_or_default().to_string());
            }
            Ok(fields.join("\t"))
        };
        self.write(|out| {
            let (header, keys) = match v.len() {
                1 => (false, None),
                _ => {
                    let header = v[1].coerce(&Type::boolean())?;
                    let keys = match v.get(2) {
                        Some(keys) => Some(
                            items_of(&keys.coerce(&Type::array(Type::string()))?)?
                                .iter()
                                .map(|k| k.coerce(&Type::string()))
                                .collect::<Result<Vec<_>>>()?,
                        ),
                        None => None,
                    };
                    (matches!(header.data, Data::Boolean(true)), keys)
                }
            };
            let mut lines = Vec::new();
            if is_struct {
                let Kind::Struct { def, .. } = &a.item_type.kind else {
                    return Err(python(""));
                };
                let names: Vec<&str> = def.members.iter().map(|(k, _)| k.as_str()).collect();
                if header {
                    let header = match keys {
                        Some(keys) => keys,
                        None => names.iter().map(|k| Value::string(*k)).collect(),
                    };
                    if header.len() != names.len() {
                        return Err(EvalError::eval(
                            e.pos,
                            "write_tsv(): header length differs from struct field count",
                        ));
                    }
                    lines.push(line(&header, None)?);
                }
                for row in items_of(&v[0])? {
                    let Data::Struct(s) = &row.data else {
                        return Err(python(""));
                    };
                    let mut values = Vec::with_capacity(names.len());
                    for name in &names {
                        let m = s.member(name).ok_or_else(|| python(py::repr(name)))?;
                        values.push(m.resolved(row.expr));
                    }
                    lines.push(line(&values, row.expr)?);
                }
            } else {
                if let Some(keys) = &keys {
                    lines.push(line(keys, None)?);
                }
                for row in items_of(&v[0])? {
                    let Data::Array(_) = &row.data else {
                        return Err(python(""));
                    };
                    let parts = items_of(&row)?;
                    if keys.as_ref().is_some_and(|k| k.len() != parts.len()) {
                        return Err(EvalError::eval(
                            e.pos,
                            "write_tsv(): row length differs from header length",
                        ));
                    }
                    lines.push(line(&parts, row.expr)?);
                }
            }
            for l in lines {
                out.extend_from_slice(l.as_bytes());
                out.push(b'\n');
            }
            Ok(())
        })
    }

    /// `lhs[rhs]` for arrays, maps and (from `read_json()`) objects.
    fn at(&self, args: &[Expr], lhs: &Value, rhs: &Value) -> Result<Value> {
        let out_of_bounds =
            |msg: &str| EvalError::new(EvalErrorKind::OutOfBounds, Some(args[1].pos), msg);
        match &lhs.data {
            Data::Map(m) => {
                let mut key = rhs.clone();
                if let Kind::Map { key: key_type, .. } = &args[0].ty.kind {
                    key = self.source_relative(&key, key_type)?;
                }
                let mut ans = None;
                for (k, v) in &m.entries {
                    if key.py_eq(k)? {
                        ans = Some(v.resolved(lhs.expr));
                    }
                }
                ans.ok_or_else(|| out_of_bounds("Map key not found"))
            }
            Data::Struct(s) => {
                let mut name = None;
                if rhs.ty().coerces(&Type::string(), true) {
                    match rhs.coerce(&Type::string()) {
                        Ok(k) => name = k.as_str().map(str::to_string),
                        Err(err) if err.is_runtime() => {}
                        Err(err) => return Err(err),
                    }
                }
                name.and_then(|k| s.member(&k).map(|m| m.resolved(lhs.expr)))
                    .ok_or_else(|| out_of_bounds("struct member not found"))
            }
            _ => {
                let arr = lhs.coerce(&Type::array(Type::any()))?;
                let index = rhs.coerce(&Type::int())?;
                match (&arr.data, &index.data) {
                    (Data::Array(a), Data::Int(i)) if *i >= 0 && (*i as usize) < a.items.len() => {
                        Ok(a.items[*i as usize].resolved(arr.expr))
                    }
                    _ => Err(out_of_bounds("Array index out of bounds")),
                }
            }
        }
    }

    /// miniwdl's `_coerce_source_relative_path`: coerce, and resolve the paths in
    /// the value.
    fn source_relative(&self, value: &Value, ty: &Type) -> Result<Value> {
        let value = value.coerce(ty)?;
        let value = value.rewrite_paths(&mut |path, directory| {
            let path = if directory {
                format!("{}/", path.trim_end_matches('/'))
            } else {
                path.to_string()
            };
            self.files.resolve_source_relative(&path).map(Some)
        })?;
        value.coerce(ty)
    }

    fn size(&self, e: &Expr, args: &[Expr], v: &[Value]) -> Result<Value> {
        let unit = match v.get(1) {
            Some(u) => Some(u.coerce(&Type::string())?),
            None => None,
        };
        let ty = &args[0].ty;
        let paths = if stdlib::contains_paths(ty) {
            v[0].clone()
        } else if let (Some(item), Kind::Array { nonempty, .. }) = (ty.item(), &ty.kind) {
            if item.coerces(&Type::file().with_optional(true), true) {
                v[0].coerce(&Type::array_of(Type::file().with_optional(true), *nonempty))?
            } else {
                v[0].coerce(&Type::file().with_optional(true))?
            }
        } else {
            v[0].coerce(&Type::file().with_optional(true))?
        };
        let mut total: u64 = 0;
        paths.rewrite_paths(&mut |path, directory| {
            let local = if directory {
                format!("{}/", path.trim_end_matches('/'))
            } else {
                path.to_string()
            };
            let local = self.files.devirtualize(&local)?;
            total = total.saturating_add(pathsize(&local).map_err(python)?);
            Ok(Some(path.to_string()))
        })?;
        let mut ans = total as f64;
        if let Some(unit) = unit {
            let unit = unit.as_str().unwrap_or_default();
            match BYTE_UNITS.iter().find(|(u, _)| *u == unit) {
                Some((_, n)) => ans /= *n as f64,
                None => {
                    return Err(EvalError::eval(
                        e.pos,
                        format!("size(): invalid unit {unit}"),
                    ));
                }
            }
        }
        Ok(Value::float(ans))
    }

    fn collect_by_key(&self, e: &Expr, arr: &Value) -> Result<Value> {
        let Data::Array(a) = &arr.data else {
            return Err(python(""));
        };
        let Kind::Pair { left, right } = &a.item_type.kind else {
            return Err(python(""));
        };
        let mut items: Vec<(Value, Vec<Value>)> = Vec::new();
        let mut buckets: Vec<(String, Vec<usize>)> = Vec::new();
        for p in items_of(arr)? {
            let Data::Pair(pair) = &p.data else {
                return Err(python(""));
            };
            let k = pair.left.resolved(p.expr).coerce(left)?;
            let v = pair.right.resolved(p.expr).coerce(right)?;
            let bucket = format!("{}::{}", k.ty(), sorted(k.to_json()?).dumps(None));
            let mut found = false;
            if let Some((_, indices)) = buckets.iter().find(|(b, _)| *b == bucket) {
                for &i in indices {
                    if k.py_eq(&items[i].0)? {
                        items[i].1.push(v.clone());
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                items.push((k, vec![v]));
                let i = items.len() - 1;
                match buckets.iter_mut().find(|(b, _)| *b == bucket) {
                    Some((_, indices)) => indices.push(i),
                    None => buckets.push((bucket, vec![i])),
                }
            }
        }
        let entries = items
            .into_iter()
            .map(|(k, vs)| (k, Value::array((**right).clone(), vs)))
            .collect();
        Ok(
            Value::map((**left).clone(), Type::array((**right).clone()), entries)
                .with_expr(Some(e.pos)),
        )
    }

    /// Read a file's text as Python's `open(path, "r").read()` does.
    fn read(&self, file: &Value) -> Result<String> {
        let path = self.files.devirtualize(file.as_str().unwrap_or_default())?;
        let bytes = std::fs::read(&path).map_err(|e| python(py::os_error(&e, &path)))?;
        py::decode_text(&bytes).map_err(python)
    }

    /// Write a new file in the write directory (miniwdl's `StdLib._write`), and
    /// return it as a File value.
    fn write(&self, serialize: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> Result<Value> {
        let dir = self.files.write_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| python(py::os_error(&e, &dir.to_string_lossy())))?;
        let (mut file, path) = temp_file(&dir)?;
        let mut buf = Vec::new();
        let result = serialize(&mut buf);
        let path_str = path.to_string_lossy().to_string();
        file.write_all(&buf)
            .map_err(|e| python(py::os_error(&e, &path_str)))?;
        result?;
        drop(file);
        add_permissions(&path, 0o660).map_err(|e| python(py::os_error(&e, &path_str)))?;
        Value::file(&self.files.virtualize(&path_str)?)
    }
}

/// The value of a string literal without placeholders (miniwdl's
/// `String.literal`).
pub fn string_literal(lit: &crate::typed::StringLit) -> Option<String> {
    let parts = match lit.multiline {
        true => multiline_parts(&lit.parts),
        false => lit.parts.clone(),
    };
    let mut out = String::new();
    for part in parts {
        match part {
            // (None for a multi-line string that ends with an unfinished escape)
            StringPart::Text(t) => out.push_str(&decode_escapes(&t)?),
            StringPart::Placeholder(_) => return None,
        }
    }
    Some(out)
}

/// The parts of a WDL 1.2 multi-line string as miniwdl's `MultiLineString`
/// evaluates them, before decoding escapes: without escaped newlines (and the
/// spaces after them), the whitespace after `<<<` up to the first newline and
/// before `>>>` from the last newline, and the indentation common to its lines.
fn multiline_parts(parts: &[StringPart]) -> Vec<StringPart> {
    let mut parts: Vec<StringPart> = parts
        .iter()
        .map(|part| match part {
            StringPart::Text(t) => {
                let mut lines: Vec<String> = t.split('\n').map(str::to_string).collect();
                for j in 0..lines.len() - 1 {
                    let line = &lines[j];
                    let backslashes = line.len() - line.trim_end_matches('\\').len();
                    if backslashes % 2 == 1 {
                        lines[j].pop();
                        lines[j + 1] = lines[j + 1].trim_start_matches([' ', '\t']).to_string();
                    } else {
                        lines[j].push('\n');
                    }
                }
                StringPart::Text(lines.concat())
            }
            StringPart::Placeholder(_) => part.clone(),
        })
        .collect();
    if let Some(StringPart::Text(t)) = parts.first_mut() {
        let s = t.trim_start_matches([' ', '\t']);
        *t = s.strip_prefix('\n').unwrap_or(s).to_string();
    }
    if let Some(StringPart::Text(t)) = parts.last_mut() {
        let s = t.trim_end_matches([' ', '\t']);
        *t = s.strip_suffix('\n').unwrap_or(s).to_string();
    }
    dedent_parts(&parts)
}

/// miniwdl's `String._dedent`: remove the whitespace common to the start of the
/// non-blank lines, looking at the text with `~{}` in place of each placeholder.
fn dedent_parts(parts: &[StringPart]) -> Vec<StringPart> {
    let pseudo: String = parts
        .iter()
        .map(|p| match p {
            StringPart::Text(t) => t.as_str(),
            StringPart::Placeholder(_) => "~{}",
        })
        .collect();
    let mut common: Option<usize> = None;
    for line in pseudo.split('\n') {
        let len = line.chars().count();
        let ws = len - line.trim_start_matches(py::is_space).chars().count();
        if ws < len {
            common = Some(common.map_or(ws, |c| c.min(ws)));
        }
    }
    let common = match common {
        None | Some(0) => return parts.to_vec(),
        Some(c) => c,
    };
    let mut out = Vec::with_capacity(parts.len());
    let mut at_new_line = true;
    for part in parts {
        match part {
            StringPart::Placeholder(_) => {
                at_new_line = false;
                out.push(part.clone());
            }
            StringPart::Text(t) => {
                let mut lines = Vec::new();
                for line in t.split('\n') {
                    if at_new_line {
                        lines.push(line.chars().skip(common).collect::<String>());
                    } else {
                        lines.push(line.to_string());
                    }
                    at_new_line = true;
                }
                let text = lines.join("\n");
                at_new_line = text.ends_with('\n');
                out.push(StringPart::Text(text));
            }
        }
    }
    out
}

/// `+`, `-`, `*`, `/`, `min` and `max` on numbers, in the operation's type.
fn arithmetic(function: &str, ty: &Type, l: &Value, r: &Value) -> Result<Value> {
    let l = l.coerce(ty)?;
    let r = r.coerce(ty)?;
    match (&l.data, &r.data) {
        (Data::Int(a), Data::Int(b)) => {
            let (a, b) = (*a, *b);
            let overflow = || python(py::INT_OVERFLOW);
            Ok(Value::int(match function {
                "_add" | "_interpolation_add" => a.checked_add(b).ok_or_else(overflow)?,
                "_sub" => a.checked_sub(b).ok_or_else(overflow)?,
                "_mul" => a.checked_mul(b).ok_or_else(overflow)?,
                "_div" => py::floor_div(a, b).map_err(python)?,
                "min" => a.min(b),
                _ => a.max(b),
            }))
        }
        (Data::Float(a), Data::Float(b)) => {
            let (a, b) = (*a, *b);
            Ok(Value::float(match function {
                "_add" | "_interpolation_add" => a + b,
                "_sub" => a - b,
                "_mul" => a * b,
                "_div" => {
                    if b == 0.0 {
                        return Err(python("float division by zero"));
                    }
                    a / b
                }
                // Python's min() and max() keep the first argument unless the
                // second compares smaller (greater)
                "min" => {
                    if b < a {
                        b
                    } else {
                        a
                    }
                }
                _ => {
                    if b > a {
                        b
                    } else {
                        a
                    }
                }
            }))
        }
        _ => Err(python("")),
    }
}

/// The name of the Python type of a value's underlying data.
fn py_type(v: &Value) -> &'static str {
    match v.data {
        Data::Null => "NoneType",
        Data::Boolean(_) => "bool",
        Data::Int(_) => "int",
        Data::Float(_) => "float",
        Data::String(_) | Data::File(_) | Data::Directory(_) => "str",
        Data::Array(_) | Data::Map(_) => "list",
        Data::Pair(_) => "tuple",
        Data::Struct(_) => "dict",
    }
}

/// `<`, `<=`, `>` or `>=` on the values' underlying Python data.
fn compare(function: &str, l: &Value, r: &Value) -> Result<bool> {
    use std::cmp::Ordering;
    let op = match function {
        "_lt" => "<",
        "_lte" => "<=",
        "_gt" => ">",
        _ => ">=",
    };
    let number = |v: &Value| match v.data {
        Data::Boolean(b) => Some(Err(i64::from(b))),
        Data::Int(i) => Some(Err(i)),
        Data::Float(x) => Some(Ok(x)),
        _ => None,
    };
    let ord: Option<Ordering> = match (number(l), number(r)) {
        (Some(a), Some(b)) => match (a, b) {
            (Err(a), Err(b)) => Some(a.cmp(&b)),
            (Ok(a), Ok(b)) => a.partial_cmp(&b),
            (Err(a), Ok(b)) => py::cmp_int_float(a, b),
            (Ok(a), Err(b)) => py::cmp_int_float(b, a).map(Ordering::reverse),
        },
        _ => match (l.as_str(), r.as_str()) {
            (Some(a), Some(b)) => Some(a.cmp(b)),
            _ => {
                return Err(python(format!(
                    "'{op}' not supported between instances of '{}' and '{}'",
                    py_type(l),
                    py_type(r)
                )));
            }
        },
    };
    Ok(match ord {
        None => false,
        Some(o) => match function {
            "_lt" => o == Ordering::Less,
            "_lte" => o != Ordering::Greater,
            "_gt" => o == Ordering::Greater,
            _ => o != Ordering::Less,
        },
    })
}

/// The items of an array value, each resolved against the array.
fn items_of(v: &Value) -> Result<Vec<Value>> {
    match &v.data {
        Data::Array(a) => Ok(a.items.iter().map(|i| i.resolved(v.expr)).collect()),
        _ => Err(python(not_iterable(v))),
    }
}

fn not_iterable(v: &Value) -> String {
    format!("'{}' object is not iterable", py_type(v))
}

/// The items Python finds iterating over a value's data, for functions that don't
/// coerce their array argument (e.g. `prefix()`); only arrays and pairs yield
/// values that can be coerced.
fn py_items(v: &Value) -> Result<Vec<Value>> {
    match &v.data {
        Data::Array(_) => items_of(v),
        Data::Pair(p) => Ok(vec![p.left.resolved(v.expr), p.right.resolved(v.expr)]),
        Data::String(s) | Data::File(s) | Data::Directory(s) if s.is_empty() => Ok(vec![]),
        Data::Map(m) if m.entries.is_empty() => Ok(vec![]),
        Data::Struct(s) if s.members.is_empty() => Ok(vec![]),
        Data::String(_) | Data::File(_) | Data::Directory(_) | Data::Struct(_) => {
            Err(python("'str' object has no attribute 'coerce'"))
        }
        Data::Map(_) => Err(python("'tuple' object has no attribute 'coerce'")),
        _ => Err(python(not_iterable(v))),
    }
}

/// miniwdl's `_parse_lines`: lines without their endings (and trailing `\r`s).
fn parse_lines(s: &str) -> Vec<String> {
    if s.is_empty() {
        return vec![];
    }
    s.strip_suffix('\n')
        .unwrap_or(s)
        .split('\n')
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect()
}

/// miniwdl's `_parse_tsv_objects`: the rows of a TSV file as maps, keyed by the
/// file's header line or by `keys` (when `header`, the file's first line is a
/// header to skip). Error messages name `function` and, if given, `filename`.
fn parse_objects(
    s: &str,
    header: bool,
    keys: Option<Vec<String>>,
    function: &str,
    filename: &str,
) -> Result<Vec<Value>> {
    let lines: Vec<Vec<String>> = parse_lines(s)
        .iter()
        .map(|l| l.split('\t').map(str::to_string).collect())
        .collect();
    let in_file = match filename {
        "" => String::new(),
        f => format!(": {f}"),
    };
    let (keys, rows) = match keys {
        None => {
            let Some((keys, rows)) = lines.split_first() else {
                return Ok(vec![]);
            };
            (keys.clone(), rows)
        }
        Some(keys) => {
            if header && !lines.is_empty() && lines[0].len() != keys.len() {
                return Err(EvalError::input(format!(
                    "{function}(): file header has {} columns, but {} column names were specified{in_file}",
                    lines[0].len(),
                    keys.len()
                )));
            }
            let rows = if header {
                lines.get(1..).unwrap_or_default()
            } else {
                &lines[..]
            };
            (keys, rows)
        }
    };
    if keys.is_empty() && rows.is_empty() {
        return Ok(vec![]);
    }
    let mut seen = HashSet::new();
    for key in &keys {
        if key.is_empty() {
            return Err(EvalError::input(format!(
                "{function}(): file has an empty column name{in_file}"
            )));
        }
        if !seen.insert(key) {
            return Err(EvalError::input(format!(
                "{function}(): file has duplicate column name \"{key}\"{in_file}"
            )));
        }
    }
    rows.iter()
        .map(|row| {
            if row.len() != keys.len() {
                return Err(EvalError::input(format!(
                    "{function}(): file's tab-separated lines are ragged"
                )));
            }
            let entries = keys
                .iter()
                .zip(row)
                .map(|(k, v)| (Value::string(k.as_str()), Value::string(v.as_str())))
                .collect();
            Ok(Value::map(Type::string(), Type::string(), entries))
        })
        .collect()
}

/// The texts of an array of strings (`Array[String]+` if `nonempty`).
fn strings(v: &Value, nonempty: bool) -> Result<Vec<String>> {
    let arr = v.coerce(&Type::array_of(Type::string(), nonempty))?;
    items_of(&arr)?
        .iter()
        .map(|s| {
            Ok(s.coerce(&Type::string())?
                .as_str()
                .unwrap_or_default()
                .to_string())
        })
        .collect()
}

/// JSON with object keys sorted, as `json.dumps(..., sort_keys=True)` writes it.
fn sorted(j: Json) -> Json {
    match j {
        Json::Array(items) => Json::Array(items.into_iter().map(sorted).collect()),
        Json::Object(members) => {
            let mut members: Vec<(String, Json)> =
                members.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            members.sort_by(|a, b| a.0.cmp(&b.0));
            Json::Object(members)
        }
        j => j,
    }
}

const BYTE_UNITS: &[(&str, u64)] = &[
    ("B", 1),
    ("K", 1000),
    ("KB", 1000),
    ("Ki", 1024),
    ("KiB", 1024),
    ("M", 1000000),
    ("MB", 1000000),
    ("Mi", 1048576),
    ("MiB", 1048576),
    ("G", 1000000000),
    ("GB", 1000000000),
    ("Gi", 1073741824),
    ("GiB", 1073741824),
    ("T", 1000000000000),
    ("TB", 1000000000000),
    ("Ti", 1099511627776),
    ("TiB", 1099511627776),
];

/// miniwdl's `pathsize`: a file's size, or the total size of the files under a
/// directory (not counting symbolic links), with Python's error messages.
fn pathsize(path: &str) -> std::result::Result<u64, String> {
    let is_dir = Path::new(path).is_dir();
    if !is_dir {
        return std::fs::metadata(path)
            .map(|m| m.len())
            .map_err(|e| py::os_error(&e, path));
    }
    fn walk(dir: &Path) -> std::result::Result<u64, String> {
        let name = dir.to_string_lossy();
        let entries = std::fs::read_dir(dir).map_err(|e| py::os_error(&e, &name))?;
        let mut total = 0u64;
        for entry in entries {
            let entry = entry.map_err(|e| py::os_error(&e, &name))?;
            let ty = entry.file_type().map_err(|e| py::os_error(&e, &name))?;
            let p = entry.path();
            if ty.is_symlink() {
                continue;
            }
            if ty.is_dir() {
                total = total.saturating_add(walk(&p)?);
            } else {
                let m =
                    std::fs::metadata(&p).map_err(|e| py::os_error(&e, &p.to_string_lossy()))?;
                total = total.saturating_add(m.len());
            }
        }
        Ok(total)
    }
    walk(Path::new(path))
}

/// A new file in `dir` named like Python's `tempfile` names them (`tmpXXXXXXXX`).
fn temp_file(dir: &Path) -> Result<(std::fs::File, PathBuf)> {
    for name in py::temp_names("tmp") {
        let path = dir.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(python(py::os_error(&e, &path.to_string_lossy()))),
        }
    }
    Err(python("No usable temporary file name found"))
}

#[cfg(unix)]
fn add_permissions(path: &Path, bits: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode((mode & 0o7777) | bits),
    )
}

#[cfg(not(unix))]
fn add_permissions(_path: &Path, _bits: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StandaloneChecker, parse_bound_decl, parse_expr};

    /// Evaluate as `miniwdl eval` does: the value as JSON, or the error's class,
    /// message and position.
    fn eval_in(version: Version, decls: &[&str], expr: &str) -> String {
        let mut checker = StandaloneChecker::new(version, true);
        let evaluator = Evaluator::new(version, &PlainFiles);
        let mut env = Env::new();
        for text in decls {
            let d = checker
                .decl(&parse_bound_decl(text, version).unwrap())
                .unwrap();
            let v = evaluator.eval(d.expr.as_ref().unwrap(), &env).unwrap();
            env = env.bind(d.name, v);
        }
        let e = checker.expr(&parse_expr(expr, version).unwrap()).unwrap();
        match evaluator.eval(&e, &env).and_then(|v| v.to_json()) {
            Ok(json) => json.dumps(None),
            Err(err) => {
                let pos = err.pos.map_or(String::new(), |p| format!(" at {p}"));
                format!("{}: {}{pos}", err.kind.name(), err.message)
            }
        }
    }

    fn eval(expr: &str) -> String {
        eval_in(Version::V1_1, &[], expr)
    }

    #[test]
    fn values() {
        assert_eq!(eval("1 + 2 * 3"), "7");
        assert_eq!(eval("[1, 2.5]"), "[1.0, 2.5]");
        assert_eq!(eval(r#"{"b": [1], "a": []}"#), r#"{"b": [1], "a": []}"#);
        assert_eq!(eval("min(1, 2.5) + floor(2.5) + round(-0.5)"), "2.0");
        assert_eq!(
            eval(r#""~{1.5} ~{true} ~{sep=',' [1,2]} ~{None}""#),
            r#""1.500000 true 1,2 ""#
        );
        assert_eq!(eval(r#"sub("aaa", "a*", "X")"#), r#""XX""#);
        assert_eq!(
            eval(r#"read_lines(write_lines(["a", "b"]))"#),
            r#"["a", "b"]"#
        );
    }

    #[test]
    fn declarations() {
        let decls = ["Int n = 42", "Array[Int] a = [n, n/2]"];
        assert_eq!(eval_in(Version::V1_1, &decls, "a[1]"), "21");
        // bound as evaluated, without coercion to the declared type
        assert_eq!(eval_in(Version::V1_1, &["Float x = 1"], "x"), "1");
    }

    #[test]
    fn errors() {
        assert_eq!(
            eval_in(Version::V1_0, &[], "1 / 0"),
            "EvalError: integer division or modulo by zero at (1:1)"
        );
        assert_eq!(
            eval("[1, 2][3]"),
            "OutOfBounds: Array index out of bounds at (1:8)"
        );
        assert_eq!(
            eval("as_map([(1, 2), (1, 3)])"),
            "EvalError: duplicate keys supplied to as_map(): 1 at (1:1)"
        );
        assert_eq!(
            eval("select_first([if false then 1 else None])"),
            "EvalError: select_first() given empty or all-null array; prevent this or append \
             a default value at (1:1)"
        );
        assert_eq!(
            eval("transpose([[1, 2], [3]])"),
            "EvalError: transpose(): ragged input matrix at (1:1)"
        );
        // a multi-line string loses the spaces at its end, and with them what
        // its last backslash escaped
        for text in [r"<<< a\ >>>", r"<<< a\ ~{1} b\ >>>"] {
            assert_eq!(
                eval_in(Version::V1_2, &[], text),
                "EvalError: the string ends with an unfinished escape at (1:1)"
            );
        }
        assert_eq!(eval_in(Version::V1_2, &[], r"<<< a\\ >>>"), r#""a\\""#);
        assert_eq!(eval_in(Version::V1_2, &[], r"<<< a\  b >>>"), r#""a\\  b""#);
        // more than could be allocated
        for n in ["1000000000000000", "4611686018427387904"] {
            assert_eq!(
                eval(&format!("range({n})")),
                "EvalError: range() can't make an array that long at (1:1)"
            );
        }
        assert_eq!(eval("length(range(100000))"), "100000");
    }

    #[test]
    fn wdl_1_2() {
        let eval = |expr: &str| eval_in(Version::V1_2, &[], expr);
        assert_eq!(eval("2 ** 10 + 2.0 ** -1"), "1024.5");
        assert_eq!(
            eval("2 ** -1"),
            "EvalError: integer exponentiation with negative exponent at (1:1)"
        );
        assert_eq!(
            eval("(-8.0) ** 0.5"),
            "EvalError: exponentiation result is not a real Float at (1:1)"
        );
        assert_eq!(
            eval(r#"[find("abcabc", "b.*"), find("abc", "x")]"#),
            r#"["bcabc", null]"#
        );
        assert_eq!(eval(r#"matches("abc", "^b")"#), "false");
        assert_eq!(
            eval(r#"join_paths("/a/", ["b", "../c", "."])"#),
            r#""/a/c""#
        );
        assert_eq!(
            eval(r#"join_paths(["a", "b"])"#),
            "EvalError: join_paths() relative path resolution requires runtime context at (1:1)"
        );
        assert_eq!(eval("chunk([1, 2, 3], 2)"), "[[1, 2], [3]]");
        assert_eq!(eval(r#"values({"a": 1, "b": 2})"#), "[1, 2]");
        assert_eq!(
            eval("[contains([1, 2], 2), contains([[1]], [2])]"),
            "[true, false]"
        );
        assert_eq!(
            eval(
                r#"[contains_key({"a": {"b": 1}}, ["a", "b"]), contains_key(object {a: None}, ["a", "b"])]"#
            ),
            "[true, false]"
        );
        assert_eq!(eval(r#"select_first([None], "default")"#), r#""default""#);
        assert_eq!(eval(r#"length("héllo") + length({"a": 1})"#), "6");
        assert_eq!(eval("<<<\n    a\n      b ~{1 + 1}\n  >>>"), r#""a\n  b 2""#);
        assert_eq!(
            eval(r#"read_tsv(write_lines(["a\tb", "1\t2"]), true)"#),
            r#"[{"a": "1", "b": "2"}]"#
        );
        assert_eq!(
            eval(r#"read_lines(write_tsv([["1", "2"]], true, ["x", "y"]))"#),
            r#"["x\ty", "1\t2"]"#
        );
    }
}
