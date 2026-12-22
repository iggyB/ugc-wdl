//! WDL values at runtime, ported from miniwdl's `WDL.Value`: coercion between
//! types, the text and JSON forms of values, and equality, with miniwdl's error
//! messages.
//!
//! Like miniwdl, a value remembers the expression that produced it, so that errors
//! found later (such as a failed coercion) point at that expression. Where miniwdl
//! stores the expression in every value, a value here stores it only when it
//! differs from its parent's: `expr: None` in an item of an array means "the
//! array's expression". Code that takes an item out of a compound value resolves
//! that with [`Value::resolved`].

use std::rc::Rc;

use crate::Pos;
use crate::json::Json;
use crate::py;
use crate::types::{Kind, Type};

/// A runtime value.
#[derive(Debug, Clone)]
pub struct Value {
    pub data: Data,
    /// The expression that produced the value, if different from its parent's.
    pub expr: Option<Pos>,
}

#[derive(Debug, Clone)]
pub enum Data {
    Null,
    Boolean(bool),
    Int(i64),
    Float(f64),
    String(Rc<str>),
    File(Rc<str>),
    Directory(Rc<str>),
    Array(Rc<Array>),
    Map(Rc<Map>),
    Pair(Rc<Pair>),
    Struct(Rc<Struct>),
}

#[derive(Debug)]
pub struct Array {
    pub item_type: Type,
    pub items: Vec<Value>,
}

#[derive(Debug)]
pub struct Map {
    pub key_type: Type,
    pub value_type: Type,
    /// Entries in order. Keys may repeat (miniwdl keeps a list of pairs).
    pub entries: Vec<(Value, Value)>,
}

#[derive(Debug)]
pub struct Pair {
    pub left_type: Type,
    pub right_type: Type,
    pub left: Value,
    pub right: Value,
}

/// A struct instance, or an object (from an object literal or `read_json()`)
/// pending coercion to a struct type.
#[derive(Debug)]
pub struct Struct {
    /// A [`Kind::Struct`] or [`Kind::Object`] type.
    pub ty: Type,
    /// Members in order, each name once.
    pub members: Vec<(String, Value)>,
    /// Names of members the value was initialized with that the struct type lacks.
    pub extra: Vec<String>,
}

impl Struct {
    pub fn member(&self, name: &str) -> Option<&Value> {
        self.members.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
}

/// An error evaluating WDL, as miniwdl raises it.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalError {
    pub kind: EvalErrorKind,
    /// Where the error is reported, for errors that carry a position.
    pub pos: Option<Pos>,
    pub message: String,
}

/// miniwdl's runtime error classes, and a stand-in for other Python exceptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalErrorKind {
    /// `WDL.Error.EvalError`
    Eval,
    /// `WDL.Error.OutOfBounds`
    OutOfBounds,
    /// `WDL.Error.EmptyArray`
    EmptyArray,
    /// `WDL.Error.NullValue`
    NullValue,
    /// `WDL.Error.InputError`
    Input,
    /// `WDL.Error.RuntimeError`, which miniwdl raises in place of an `EvalError`
    /// when the value at fault didn't come from an expression.
    Runtime,
    /// `WDL.runtime.OutputError`, from the runtime's file access hooks.
    Output,
    /// A Python exception other than miniwdl's own, such as `KeyError` or
    /// `ZeroDivisionError`. The enclosing expression reports it as an `EvalError`
    /// with the exception's text (`message`).
    Python,
    /// The `FileNotFoundError` from coercing `None` to a non-optional File or
    /// Directory, which the runtime catches (it's otherwise like `Python`).
    FileNotFound,
}

impl EvalErrorKind {
    /// The miniwdl class name.
    pub fn name(self) -> &'static str {
        match self {
            EvalErrorKind::Eval => "EvalError",
            EvalErrorKind::OutOfBounds => "OutOfBounds",
            EvalErrorKind::EmptyArray => "EmptyArray",
            EvalErrorKind::NullValue => "NullValue",
            EvalErrorKind::Input => "InputError",
            EvalErrorKind::Runtime => "RuntimeError",
            EvalErrorKind::Output => "OutputError",
            EvalErrorKind::Python => "Exception",
            EvalErrorKind::FileNotFound => "FileNotFoundError",
        }
    }
}

impl EvalError {
    pub fn new(kind: EvalErrorKind, pos: Option<Pos>, message: impl Into<String>) -> EvalError {
        EvalError {
            kind,
            pos,
            message: message.into(),
        }
    }

    pub fn eval(pos: Pos, message: impl Into<String>) -> EvalError {
        EvalError::new(EvalErrorKind::Eval, Some(pos), message)
    }

    pub fn input(message: impl Into<String>) -> EvalError {
        EvalError::new(EvalErrorKind::Input, None, message)
    }

    /// A Python exception with the given text (`str(exn)`).
    pub fn python(message: impl Into<String>) -> EvalError {
        EvalError::new(EvalErrorKind::Python, None, message)
    }

    /// miniwdl's frequent `EvalError(expr, msg) if expr else RuntimeError(msg)`.
    pub fn at(expr: Option<Pos>, message: impl Into<String>) -> EvalError {
        match expr {
            Some(pos) => EvalError::eval(pos, message),
            None => EvalError::new(EvalErrorKind::Runtime, None, message),
        }
    }

    /// Whether miniwdl raises this as a `WDL.Error.RuntimeError` (which expression
    /// evaluation passes through unchanged).
    pub fn is_runtime(&self) -> bool {
        !matches!(
            self.kind,
            EvalErrorKind::Python | EvalErrorKind::FileNotFound
        )
    }
}

impl std::fmt::Display for EvalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.name(), self.message)
    }
}

impl std::error::Error for EvalError {}

pub type Result<T> = std::result::Result<T, EvalError>;

/// miniwdl's `_canonicalize_local_path`.
fn canonicalize_path(value: &str, directory: bool) -> String {
    if value.contains("://") {
        return if directory {
            value.trim_end_matches('/').to_string()
        } else {
            value.to_string()
        };
    }
    let trimmed = if directory {
        value.trim_end_matches('/')
    } else {
        value
    };
    if trimmed.is_empty() {
        return if directory && value.starts_with('/') {
            "/".into()
        } else {
            String::new()
        };
    }
    py::normpath(trimmed)
}

impl Value {
    pub fn new(data: Data) -> Value {
        Value { data, expr: None }
    }

    pub fn null() -> Value {
        Value::new(Data::Null)
    }
    pub fn boolean(b: bool) -> Value {
        Value::new(Data::Boolean(b))
    }
    pub fn int(i: i64) -> Value {
        Value::new(Data::Int(i))
    }
    pub fn float(x: f64) -> Value {
        Value::new(Data::Float(x))
    }
    pub fn string(s: impl Into<Rc<str>>) -> Value {
        Value::new(Data::String(s.into()))
    }

    /// A File value, canonicalizing the path as miniwdl does.
    pub fn file(path: &str) -> Result<Value> {
        if path.ends_with('/') {
            return Err(EvalError::input(format!(
                "WDL.Value.File invalid path: {path}"
            )));
        }
        Ok(Value::new(Data::File(
            canonicalize_path(path, false).into(),
        )))
    }

    /// A Directory value, canonicalizing the path as miniwdl does.
    pub fn directory(path: &str) -> Value {
        Value::new(Data::Directory(canonicalize_path(path, true).into()))
    }

    pub fn array(item_type: Type, items: Vec<Value>) -> Value {
        Value::new(Data::Array(Rc::new(Array { item_type, items })))
    }

    pub fn map(key_type: Type, value_type: Type, entries: Vec<(Value, Value)>) -> Value {
        Value::new(Data::Map(Rc::new(Map {
            key_type,
            value_type,
            entries,
        })))
    }

    pub fn pair(left_type: Type, right_type: Type, left: Value, right: Value) -> Value {
        Value::new(Data::Pair(Rc::new(Pair {
            left_type,
            right_type,
            left,
            right,
        })))
    }

    /// A struct or object value. For a struct type, members it lacks are filled
    /// in with `None` (miniwdl's `Value.Struct` constructor).
    pub fn structure(ty: Type, members: Vec<(String, Value)>, extra: Vec<String>) -> Value {
        let mut members = members;
        if let Kind::Struct { def, .. } = &ty.kind {
            for (name, _) in &def.members {
                if !members.iter().any(|(n, _)| n == name) {
                    members.push((name.clone(), Value::null()));
                }
            }
        }
        Value::new(Data::Struct(Rc::new(Struct {
            ty: ty.with_optional(false),
            members,
            extra,
        })))
    }

    pub fn with_expr(mut self, expr: Option<Pos>) -> Value {
        self.expr = expr;
        self
    }

    /// This value taken out of a parent whose expression is `parent`.
    pub fn resolved(&self, parent: Option<Pos>) -> Value {
        Value {
            data: self.data.clone(),
            expr: self.expr.or(parent),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self.data, Data::Null)
    }

    /// The text of a String, File or Directory value.
    pub fn as_str(&self) -> Option<&str> {
        match &self.data {
            Data::String(s) | Data::File(s) | Data::Directory(s) => Some(s),
            _ => None,
        }
    }

    /// The value's type (miniwdl's `Value.type`), which is never optional except
    /// for `None`.
    pub fn ty(&self) -> Type {
        match &self.data {
            Data::Null => Type::none(),
            Data::Boolean(_) => Type::boolean(),
            Data::Int(_) => Type::int(),
            Data::Float(_) => Type::float(),
            Data::String(_) => Type::string(),
            Data::File(_) => Type::file(),
            Data::Directory(_) => Type::new(Kind::Directory),
            Data::Array(a) => Type::array_of(a.item_type.clone(), !a.items.is_empty()),
            Data::Map(m) => Type::map(m.key_type.clone(), m.value_type.clone()),
            Data::Pair(p) => Type::pair(p.left_type.clone(), p.right_type.clone()),
            Data::Struct(s) => s.ty.clone(),
        }
    }

    /// Coerce the value to `desired` (miniwdl's `Value.coerce`).
    pub fn coerce(&self, desired: &Type) -> Result<Value> {
        self.coerce_in(desired, None)
    }

    /// Coerce a value whose parent's expression is `parent`. The result keeps the
    /// value's own `expr`, so it can take the value's place in a new parent.
    pub fn coerce_in(&self, desired: &Type, parent: Option<Pos>) -> Result<Value> {
        let eff = self.expr.or(parent);
        let keep = |data: Data| {
            Ok(Value {
                data,
                expr: self.expr,
            })
        };
        match &self.data {
            Data::Null => {
                if desired.optional || desired.is_any() {
                    return Ok(self.clone());
                }
                match &desired.kind {
                    Kind::File | Kind::Directory => {
                        Err(EvalError::new(EvalErrorKind::FileNotFound, None, ""))
                    }
                    Kind::String => keep(Data::String("".into())),
                    Kind::Array { item, .. } if item.optional => {
                        let null = self.coerce_in(item, parent)?;
                        let items = vec![null.with_expr(None)];
                        keep(Data::Array(Rc::new(Array {
                            item_type: (**item).clone(),
                            items,
                        })))
                    }
                    _ => match eff {
                        Some(pos) => Err(EvalError::new(
                            EvalErrorKind::NullValue,
                            Some(pos),
                            "Null value",
                        )),
                        None => Err(EvalError::input(
                            "'None' for non-optional input/declaration",
                        )),
                    },
                }
            }
            Data::Int(i) if matches!(desired.kind, Kind::Float) => keep(Data::Float(*i as f64)),
            Data::String(s) | Data::File(s) | Data::Directory(s) => match &desired.kind {
                Kind::String => keep(Data::String(s.clone())),
                Kind::File if !matches!(self.data, Data::File(_)) => {
                    Value::file(s).map(|v| v.with_expr(self.expr))
                }
                Kind::Directory if !matches!(self.data, Data::Directory(_)) => {
                    Ok(Value::directory(s).with_expr(self.expr))
                }
                Kind::Int => match py::parse_int(s) {
                    Ok(i) => keep(Data::Int(i)),
                    Err(e) => Err(EvalError::at(
                        eff,
                        format!("coercing String to {desired}: {e}"),
                    )),
                },
                Kind::Float => match py::parse_float(s) {
                    Ok(x) => keep(Data::Float(x)),
                    Err(e) => Err(EvalError::at(
                        eff,
                        format!("coercing String to {desired}: {e}"),
                    )),
                },
                _ => self.coerce_base(desired, parent),
            },
            Data::Array(a) => {
                let Kind::Array {
                    item: desired_item,
                    nonempty,
                } = &desired.kind
                else {
                    return self.coerce_base(desired, parent);
                };
                if *nonempty && a.items.is_empty() {
                    return Err(match eff {
                        Some(pos) => EvalError::new(
                            EvalErrorKind::EmptyArray,
                            Some(pos),
                            "Empty array for Array+ input/declaration",
                        ),
                        None => EvalError::python("Empty array for Array+ input/declaration"),
                    });
                }
                if **desired_item == a.item_type || desired_item.is_any() {
                    return Ok(self.clone());
                }
                let items = a
                    .items
                    .iter()
                    .map(|v| v.coerce_in(desired_item, eff))
                    .collect::<Result<Vec<_>>>()?;
                keep(Data::Array(Rc::new(Array {
                    item_type: (**desired_item).clone(),
                    items,
                })))
            }
            Data::Map(m) => match &desired.kind {
                Kind::Map { key, value, .. } if *desired != self.ty() => {
                    let entries = m
                        .entries
                        .iter()
                        .map(|(k, v)| Ok((k.coerce_in(key, eff)?, v.coerce_in(value, eff)?)))
                        .collect::<Result<Vec<_>>>()?;
                    keep(Data::Map(Rc::new(Map {
                        key_type: (**key).clone(),
                        value_type: (**value).clone(),
                        entries,
                    })))
                }
                Kind::Struct { .. } => self.map_to_struct(m, desired, eff),
                _ => self.coerce_base(desired, parent),
            },
            Data::Pair(p) => match &desired.kind {
                Kind::Pair { left, right } if *desired != self.ty() => {
                    keep(Data::Pair(Rc::new(Pair {
                        left_type: (**left).clone(),
                        right_type: (**right).clone(),
                        left: p.left.coerce_in(left, eff)?,
                        right: p.right.coerce_in(right, eff)?,
                    })))
                }
                _ => self.coerce_base(desired, parent),
            },
            Data::Struct(s) => match &desired.kind {
                Kind::Struct { .. } => self.struct_to_struct(s, desired, eff),
                Kind::Map { .. } => self.struct_to_map(s, desired, eff),
                Kind::Any | Kind::Object { .. } => Ok(self.clone()),
                _ => Err(EvalError::at(
                    eff,
                    format!("cannot coerce struct to {desired}"),
                )),
            },
            _ => self.coerce_base(desired, parent),
        }
    }

    /// miniwdl's `Value.Base.coerce`.
    fn coerce_base(&self, desired: &Type, parent: Option<Pos>) -> Result<Value> {
        let ty = self.ty();
        match &desired.kind {
            Kind::String => Ok(Value {
                data: Data::String(self.py_str().into()),
                expr: self.expr,
            }),
            Kind::Array { item, .. } if ty.coerces(item, false) => {
                // T to Array[T]
                let v = self.coerce_in(item, parent)?;
                let item_type = (**item).clone();
                let expr = self.expr;
                let v = v.with_expr(None);
                Ok(Value {
                    data: Data::Array(Rc::new(Array {
                        item_type,
                        items: vec![v],
                    })),
                    expr,
                })
            }
            _ if !ty.coerces(desired, true) => {
                Err(EvalError::input(format!("cannot coerce {ty} to {desired}")))
            }
            _ => Ok(self.clone()),
        }
    }

    /// miniwdl's `Value.Map.coerce` to a struct type, for maps from `read_map()`
    /// and the like whose keys weren't known statically.
    fn map_to_struct(&self, m: &Map, desired: &Type, eff: Option<Pos>) -> Result<Value> {
        let Kind::Struct { name, def } = &desired.kind else {
            unreachable!()
        };
        if !m.key_type.coerces(&Type::string(), true) {
            return Err(EvalError::python(""));
        }
        let mut keys: Vec<String> = Vec::new();
        for (k, _) in &m.entries {
            let k = k.coerce_in(&Type::string(), eff)?;
            let k = k.as_str().unwrap_or_default().to_string();
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        let map_type = Type::new(Kind::Map {
            key: Box::new(m.key_type.clone()),
            value: Box::new(m.value_type.clone()),
            literal_keys: Some(Rc::new(keys)),
        });
        if let Err(e) = map_type.check(desired, true) {
            let mut msg = "unusable runtime struct initializer".to_string();
            if let Some(m) = e.0 {
                msg += ", ";
                msg += &m;
            }
            return Err(EvalError::at(eff, msg));
        }
        let mut members: Vec<(String, Value)> = Vec::new();
        for (k, v) in &m.entries {
            let k = k.coerce_in(&Type::string(), eff)?;
            let k = k.as_str().unwrap_or_default().to_string();
            let Some(member_type) = def.member(&k) else {
                // KeyError
                return Err(EvalError::python(py::repr(&k)));
            };
            let v = v.coerce_in(member_type, eff).map_err(|e| {
                if !e.is_runtime() {
                    return e;
                }
                EvalError::at(
                    eff,
                    format!(
                        "runtime type mismatch initializing {member_type} {k} member of struct {name}: {}",
                        e.message
                    ),
                )
            })?;
            dict_insert(&mut members, k, v);
        }
        Ok(Value::structure(desired.clone(), members, vec![]).with_expr(self.expr))
    }

    /// miniwdl's `Value.Struct._coerce_to_struct`.
    fn struct_to_struct(&self, s: &Struct, desired: &Type, eff: Option<Pos>) -> Result<Value> {
        let Kind::Struct { name, def } = &desired.kind else {
            unreachable!()
        };
        if let Kind::Struct { def: own, .. } = &s.ty.kind
            && own.type_id() == def.type_id()
        {
            return Ok(self.clone());
        }
        if let Err(e) = s.ty.check(desired, true) {
            let mut msg = "unusable runtime struct initializer".to_string();
            if let Some(m) = e.0 {
                msg += ", ";
                msg += &m;
            }
            return Err(EvalError::at(eff, msg));
        }
        let mut members = Vec::new();
        let mut extra = Vec::new();
        for (k, v) in &s.members {
            let Some(member_type) = def.member(k) else {
                extra.push(k.clone());
                continue;
            };
            match v.coerce_in(member_type, eff) {
                Ok(v) => members.push((k.clone(), v)),
                Err(e) if e.is_runtime() => {
                    if e.message.contains("member of struct") {
                        return Err(e);
                    }
                    return Err(EvalError::at(
                        eff,
                        format!(
                            "runtime type mismatch initializing {member_type} {k} member of struct {name}: {}",
                            e.message
                        ),
                    ));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(Value::structure(desired.clone(), members, extra).with_expr(self.expr))
    }

    /// miniwdl's `Value.Struct._coerce_to_map`, e.g. for `read_json()` to a Map.
    fn struct_to_map(&self, s: &Struct, desired: &Type, eff: Option<Pos>) -> Result<Value> {
        let Kind::Object {
            members: member_types,
        } = &s.ty.kind
        else {
            // miniwdl asserts the struct is an object
            return Err(EvalError::python(""));
        };
        let Kind::Map {
            key: key_type,
            value: value_type,
            ..
        } = &desired.kind
        else {
            unreachable!()
        };
        if !Type::string().coerces(key_type, true) {
            return Err(EvalError::at(
                eff,
                format!("cannot coerce struct member names to {desired} keys"),
            ));
        }
        let mut entries = Vec::new();
        for (k, v) in &s.members {
            if v.is_null() && !value_type.optional {
                continue;
            }
            let key = match Value::string(k.as_str()).coerce(key_type) {
                Ok(key) => key,
                Err(e) if e.is_runtime() => {
                    return Err(EvalError::at(
                        eff,
                        format!("cannot coerce struct member name {k} to {desired} key"),
                    ));
                }
                Err(e) => return Err(e),
            };
            let member_type = member_types
                .get()
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, t)| t.clone())
                .unwrap_or_else(Type::any);
            let mut value = None;
            if member_type.coerces(value_type, true) {
                match v.coerce_in(value_type, eff) {
                    Ok(v) => value = Some(v),
                    Err(e) if e.is_runtime() => {}
                    Err(e) => return Err(e),
                }
            }
            let Some(value) = value else {
                return Err(EvalError::at(
                    eff,
                    format!(
                        "cannot coerce struct member {member_type} {k} to {value_type} map value"
                    ),
                ));
            };
            entries.push((key, value));
        }
        // miniwdl gives the new map no expression
        Ok(Value::map(
            (**key_type).clone(),
            (**value_type).clone(),
            entries,
        ))
    }

    /// Python's `str()` of the value (miniwdl's `Value.__str__`), which is also
    /// how values become Strings.
    pub fn py_str(&self) -> String {
        let mut out = String::new();
        self.write_str(&mut out);
        out
    }

    fn write_str(&self, out: &mut String) {
        match &self.data {
            Data::Null => out.push_str("None"),
            Data::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
            Data::Int(i) => out.push_str(&i.to_string()),
            Data::Float(x) => out.push_str(&py::float_str(*x)),
            Data::String(s) | Data::File(s) | Data::Directory(s) => py::json_string(s, out),
            Data::Array(a) => {
                out.push('[');
                for (i, item) in a.items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.write_str(out);
                }
                out.push(']');
            }
            Data::Map(m) => {
                // a dict keyed by the keys' text: the first position, the last value
                let mut items: Vec<(String, String)> = Vec::new();
                let mut at: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                for (k, v) in &m.entries {
                    let (k, v) = (k.py_str(), v.py_str());
                    match at.get(&k) {
                        Some(&i) => items[i].1 = v,
                        None => {
                            at.insert(k.clone(), items.len());
                            items.push((k, v));
                        }
                    }
                }
                out.push('{');
                for (i, (k, v)) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(k);
                    out.push_str(": ");
                    out.push_str(v);
                }
                out.push('}');
            }
            Data::Pair(p) => {
                out.push('(');
                p.left.write_str(out);
                out.push(',');
                p.right.write_str(out);
                out.push(')');
            }
            Data::Struct(s) => {
                out.push('{');
                for (i, (k, v)) in s.members.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(k);
                    out.push_str(": ");
                    v.write_str(out);
                }
                out.push('}');
            }
        }
    }

    /// The value as JSON (miniwdl's `Value.json`).
    pub fn to_json(&self) -> Result<Json> {
        self.json_in(None)
    }

    fn json_in(&self, parent: Option<Pos>) -> Result<Json> {
        let eff = self.expr.or(parent);
        Ok(match &self.data {
            Data::Null => Json::Null,
            Data::Boolean(b) => Json::Bool(*b),
            Data::Int(i) => Json::Int(*i),
            Data::Float(x) => Json::Float(*x),
            Data::String(s) | Data::File(s) | Data::Directory(s) => Json::Str(s.to_string()),
            Data::Array(a) => Json::Array(
                a.items
                    .iter()
                    .map(|v| v.json_in(eff))
                    .collect::<Result<_>>()?,
            ),
            Data::Map(m) => {
                if !m.key_type.coerces(&Type::string(), true) {
                    return Err(EvalError::at(
                        eff,
                        format!("cannot write {} to JSON", self.ty()),
                    ));
                }
                let mut members: Vec<(String, Json)> = Vec::new();
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                for (k, v) in &m.entries {
                    let k = k.coerce_in(&Type::string(), eff)?;
                    let k = k.as_str().unwrap_or_default().to_string();
                    if !seen.insert(k.clone()) {
                        return Err(EvalError::at(
                            eff,
                            format!(
                                "cannot write {} to JSON; colliding string key {}",
                                self.ty(),
                                Json::Str(k).dumps(None)
                            ),
                        ));
                    }
                    members.push((k, v.json_in(eff)?));
                }
                Json::Object(members)
            }
            Data::Pair(p) => Json::Object(vec![
                ("left".into(), p.left.json_in(eff)?),
                ("right".into(), p.right.json_in(eff)?),
            ]),
            Data::Struct(s) => Json::Object(
                s.members
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), v.json_in(eff)?)))
                    .collect::<Result<_>>()?,
            ),
        })
    }

    /// WDL `==` (miniwdl's `Value.__eq__`): fails when the values' types can't be
    /// equated, which the type checker can only partly rule out.
    pub fn py_eq(&self, other: &Value) -> Result<bool> {
        let (lt, rt) = (self.ty(), other.ty());
        if !lt.equatable(&rt) {
            // an AssertionError
            return Err(EvalError::python(format!(
                "cannot equate {lt} {} with {rt} {}",
                self.py_str(),
                other.py_str()
            )));
        }
        Ok(match (&self.data, &other.data) {
            (Data::Null, Data::Null) => true,
            (Data::Null, _) | (_, Data::Null) => false,
            (Data::Boolean(a), Data::Boolean(b)) => a == b,
            (Data::Int(a), Data::Int(b)) => a == b,
            (Data::Float(a), Data::Float(b)) => a == b,
            (Data::Int(i), Data::Float(x)) | (Data::Float(x), Data::Int(i)) => {
                py::cmp_int_float(*i, *x) == Some(std::cmp::Ordering::Equal)
            }
            (
                Data::String(a) | Data::File(a) | Data::Directory(a),
                Data::String(b) | Data::File(b) | Data::Directory(b),
            ) => a == b,
            (Data::Array(a), Data::Array(b)) => {
                a.items.len() == b.items.len() && all_eq(a.items.iter().zip(&b.items))?
            }
            (Data::Map(a), Data::Map(b)) => {
                if a.entries.len() != b.entries.len() {
                    false
                } else {
                    let mut eq = true;
                    for ((ak, av), (bk, bv)) in a.entries.iter().zip(&b.entries) {
                        if !(ak.py_eq(bk)? && av.py_eq(bv)?) {
                            eq = false;
                            break;
                        }
                    }
                    eq
                }
            }
            (Data::Pair(a), Data::Pair(b)) => a.left.py_eq(&b.left)? && a.right.py_eq(&b.right)?,
            (Data::Struct(a), Data::Struct(b)) => {
                if a.members.len() != b.members.len() {
                    false
                } else {
                    let mut eq = true;
                    for (k, av) in &a.members {
                        match b.member(k) {
                            Some(bv) if av.py_eq(bv)? => {}
                            _ => {
                                eq = false;
                                break;
                            }
                        }
                    }
                    eq
                }
            }
            // Python compares the underlying lists, tuples and dicts; values of
            // equatable types don't get here
            _ => false,
        })
    }

    /// A value of type `ty` from JSON (miniwdl's `Value.from_json`), as for inputs.
    pub fn from_json(ty: &Type, j: &Json) -> Result<Value> {
        match (&ty.kind, j) {
            (Kind::Any, _) => return Ok(Value::infer_from_json(j)),
            (Kind::Boolean, Json::Bool(b)) => return Ok(Value::boolean(*b)),
            (Kind::Int, Json::Int(i)) => return Ok(Value::int(*i)),
            (Kind::Int, Json::Bool(b)) => return Ok(Value::int(i64::from(*b))),
            (Kind::Float, Json::Int(i)) => return Ok(Value::float(*i as f64)),
            (Kind::Float, Json::Bool(b)) => return Ok(Value::float(f64::from(u8::from(*b)))),
            (Kind::Float, Json::Float(x)) => return Ok(Value::float(*x)),
            (Kind::File, Json::Str(s)) => return Value::file(s),
            (Kind::Directory, Json::Str(s)) => return Ok(Value::directory(s)),
            (Kind::String, Json::Str(s)) => return Ok(Value::string(s.as_str())),
            (Kind::Array { item, .. }, Json::Array(items)) => {
                let items = items
                    .iter()
                    .map(|j| Value::from_json(item, j))
                    .collect::<Result<Vec<_>>>()?;
                return Ok(Value::array((**item).clone(), items));
            }
            (Kind::Pair { left, right }, Json::Object(members)) => {
                let mut lower: Vec<(String, &Json)> = Vec::new();
                for (k, v) in members {
                    dict_insert(&mut lower, k.to_lowercase(), v);
                }
                let mut names: Vec<&str> = lower.iter().map(|(k, _)| k.as_str()).collect();
                names.sort_unstable();
                if names == ["left", "right"] {
                    let get = |name: &str| lower.iter().find(|(k, _)| k == name).unwrap().1;
                    return Ok(Value::pair(
                        (**left).clone(),
                        (**right).clone(),
                        Value::from_json(left, get("left"))?,
                        Value::from_json(right, get("right"))?,
                    ));
                }
            }
            (Kind::Map { key, value, .. }, Json::Object(members))
                if Type::string().coerces(key, true) =>
            {
                let entries = members
                    .iter()
                    .map(|(k, v)| {
                        Ok((
                            Value::string(k.as_str()).coerce(key)?,
                            Value::from_json(value, v)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                return Ok(Value::map((**key).clone(), (**value).clone(), entries));
            }
            (Kind::Struct { def, .. }, Json::Object(members)) => {
                for (k, t) in &def.members {
                    if !t.optional && !members.iter().any(|(n, _)| n == k) {
                        return Err(EvalError::input(format!(
                            "initializer for struct {ty} omits required field(s)"
                        )));
                    }
                }
                let mut values = Vec::new();
                let mut extra = Vec::new();
                for (k, v) in members {
                    let Some(t) = def.member(k) else {
                        extra.push(k.clone());
                        continue;
                    };
                    match Value::from_json(t, v) {
                        Ok(v) => values.push((k.clone(), v)),
                        Err(e) if e.kind == EvalErrorKind::Input => {
                            return Err(EvalError::input(format!(
                                "couldn't initialize struct {ty} {t} {k} from {}",
                                v.dumps(None)
                            )));
                        }
                        Err(e) => return Err(e),
                    }
                }
                return Ok(Value::structure(ty.clone(), values, extra));
            }
            _ => {}
        }
        if ty.optional && *j == Json::Null {
            return Ok(Value::null());
        }
        Err(EvalError::input(format!(
            "couldn't construct {ty} from {}",
            j.dumps(None)
        )))
    }

    /// A value inferred from JSON (miniwdl's `Value._infer_from_json`): objects
    /// become object values, and arrays have item type `Any`.
    pub fn infer_from_json(j: &Json) -> Value {
        match j {
            Json::Null => Value::null(),
            Json::Bool(b) => Value::boolean(*b),
            Json::Int(i) => Value::int(*i),
            Json::Float(x) => Value::float(*x),
            Json::Str(s) => Value::string(s.as_str()),
            Json::Array(items) => Value::array(
                Type::any(),
                items.iter().map(Value::infer_from_json).collect(),
            ),
            Json::Object(members) => {
                let members: Vec<(String, Value)> = members
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::infer_from_json(v)))
                    .collect();
                let ty = Type::new(Kind::Object {
                    members: members.iter().map(|(k, v)| (k.clone(), v.ty())).collect(),
                });
                Value::structure(ty, members, vec![])
            }
        }
    }

    /// A copy with each File and Directory rewritten by `f`, which gets the path
    /// and whether it's a directory, and returns the new path or `None` to replace
    /// the value with `None` (miniwdl's `Value.rewrite_paths`).
    pub fn rewrite_paths(
        &self,
        f: &mut dyn FnMut(&str, bool) -> Result<Option<String>>,
    ) -> Result<Value> {
        let data = match &self.data {
            Data::File(p) | Data::Directory(p) => {
                let directory = matches!(self.data, Data::Directory(_));
                return Ok(match f(p, directory)? {
                    None => Value::null().with_expr(self.expr),
                    Some(path) if directory => Value::directory(&path).with_expr(self.expr),
                    Some(path) => Value::file(&path)?.with_expr(self.expr),
                });
            }
            Data::Array(a) => Data::Array(Rc::new(Array {
                item_type: a.item_type.clone(),
                items: a
                    .items
                    .iter()
                    .map(|v| v.rewrite_paths(f))
                    .collect::<Result<_>>()?,
            })),
            Data::Map(m) => Data::Map(Rc::new(Map {
                key_type: m.key_type.clone(),
                value_type: m.value_type.clone(),
                entries: m
                    .entries
                    .iter()
                    .map(|(k, v)| Ok((k.rewrite_paths(f)?, v.rewrite_paths(f)?)))
                    .collect::<Result<_>>()?,
            })),
            Data::Pair(p) => Data::Pair(Rc::new(Pair {
                left_type: p.left_type.clone(),
                right_type: p.right_type.clone(),
                left: p.left.rewrite_paths(f)?,
                right: p.right.rewrite_paths(f)?,
            })),
            Data::Struct(s) => Data::Struct(Rc::new(Struct {
                ty: s.ty.clone(),
                members: s
                    .members
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), v.rewrite_paths(f)?)))
                    .collect::<Result<_>>()?,
                extra: s.extra.clone(),
            })),
            _ => return Ok(self.clone()),
        };
        Ok(Value {
            data,
            expr: self.expr,
        })
    }
}

fn all_eq<'a>(pairs: impl Iterator<Item = (&'a Value, &'a Value)>) -> Result<bool> {
    for (a, b) in pairs {
        if !a.py_eq(b)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Python's `d[k] = v` on an insertion-ordered dict.
pub(crate) fn dict_insert<V>(items: &mut Vec<(String, V)>, k: String, v: V) {
    match items.iter_mut().find(|(n, _)| *n == k) {
        Some(slot) => slot.1 = v,
        None => items.push((k, v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Maps with many keys, whose texts are looked up in a table.
    #[test]
    fn big_maps() {
        let entries = |n: i64| -> Vec<(Value, Value)> {
            (0..n)
                .map(|i| (Value::string(format!("k{i}")), Value::int(i)))
                .collect()
        };
        let map = Value::map(Type::string(), Type::int(), entries(1000));
        let Ok(Json::Object(members)) = map.to_json() else {
            panic!();
        };
        assert_eq!(members.len(), 1000);
        assert_eq!(members[999], ("k999".to_string(), Json::Int(999)));
        // keys that are the same text can't be written as JSON
        let mut twice = entries(1000);
        twice.push((Value::string("k7"), Value::int(-7)));
        let map = Value::map(Type::string(), Type::int(), twice);
        assert_eq!(
            map.to_json().unwrap_err().message,
            "cannot write Map[String,Int] to JSON; colliding string key \"k7\""
        );
        // as text, the key stays where it first was, with the last value
        let text = map.py_str();
        assert!(
            text.starts_with(r#"{"k0": 0, "k1": 1, "#),
            "{}",
            &text[..40]
        );
        assert!(text.contains(r#", "k7": -7, "k8": 8, "#));
        assert!(text.ends_with(r#", "k999": 999}"#));
    }
    use crate::types::StructDef;

    fn ints(xs: &[i64]) -> Value {
        Value::array(Type::int(), xs.iter().map(|&x| Value::int(x)).collect())
    }

    #[test]
    fn strings() {
        assert_eq!(Value::float(1.5).py_str(), "1.500000");
        assert_eq!(Value::string("a\"é").py_str(), "\"a\\\"\\u00e9\"");
        assert_eq!(ints(&[1, 2]).py_str(), "[1, 2]");
        let pair = Value::pair(
            Type::int(),
            Type::string(),
            Value::int(1),
            Value::string("x"),
        );
        assert_eq!(pair.py_str(), "(1,\"x\")");
        let map = Value::map(
            Type::int(),
            Type::float(),
            vec![
                (Value::int(1), Value::int(2)),
                (Value::int(3), Value::float(4.0)),
                (Value::int(1), Value::float(5.0)),
            ],
        );
        assert_eq!(map.py_str(), "{1: 5.000000, 3: 4.000000}");
    }

    #[test]
    fn coercions() {
        let v = Value::int(3).coerce(&Type::float()).unwrap();
        assert!(matches!(v.data, Data::Float(x) if x == 3.0));
        let v = Value::string(" 42 ").coerce(&Type::int()).unwrap();
        assert!(matches!(v.data, Data::Int(42)));
        let e = Value::string("x")
            .with_expr(Some(Pos::default()))
            .coerce(&Type::int())
            .unwrap_err();
        assert_eq!(
            e.message,
            "coercing String to Int: invalid literal for int() with base 10: 'x'"
        );
        assert_eq!(e.kind, EvalErrorKind::Eval);
        let v = Value::int(1).coerce(&Type::array(Type::string())).unwrap();
        assert_eq!(v.py_str(), "[\"1\"]");
        let e = Value::null().coerce(&Type::int()).unwrap_err();
        assert_eq!(e.message, "'None' for non-optional input/declaration");
        let e = ints(&[])
            .coerce(&Type::array_of(Type::int(), true))
            .unwrap_err();
        assert_eq!(e.kind, EvalErrorKind::Python);
        let f = Value::string("a/./b/../c").coerce(&Type::file()).unwrap();
        assert_eq!(f.as_str(), Some("a/c"));
        let e = Value::string("a/").coerce(&Type::file()).unwrap_err();
        assert_eq!(e.message, "WDL.Value.File invalid path: a/");
        assert_eq!(Value::directory("/a/b//").as_str(), Some("/a/b"));
        assert_eq!(Value::directory("///").as_str(), Some("/"));
    }

    #[test]
    fn structs() {
        let def = Rc::new(StructDef {
            members: vec![
                ("a".into(), Type::int()),
                ("b".into(), Type::string().with_optional(true)),
            ],
            unresolved: false,
        });
        let st = Type::new(Kind::Struct {
            name: "S".into(),
            def,
        });
        let obj = Value::infer_from_json(&Json::loads(r#"{"a": "7", "c": 1}"#).unwrap());
        let v = obj.coerce(&st).unwrap();
        assert_eq!(v.py_str(), "{a: 7, b: None}");
        assert_eq!(v.to_json().unwrap().dumps(None), r#"{"a": 7, "b": null}"#);
        let bad = Value::infer_from_json(&Json::loads(r#"{"a": "x"}"#).unwrap());
        assert_eq!(
            bad.coerce(&st).unwrap_err().message,
            "runtime type mismatch initializing Int a member of struct S: coercing String to Int: invalid literal for int() with base 10: 'x'"
        );
        let missing = Value::infer_from_json(&Json::loads(r#"{"b": "x"}"#).unwrap());
        assert_eq!(
            missing.coerce(&st).unwrap_err().message,
            "unusable runtime struct initializer, missing non-optional member(s) in struct S: a"
        );
        let map = obj
            .coerce(&Type::map(Type::string(), Type::string()))
            .unwrap();
        assert_eq!(map.py_str(), r#"{"a": "7", "c": "1"}"#);
    }

    #[test]
    fn equality() {
        assert!(Value::int(1).py_eq(&Value::float(1.0)).unwrap());
        assert!(!ints(&[1]).py_eq(&ints(&[1, 2])).unwrap());
        assert!(Value::null().py_eq(&Value::null()).unwrap());
        assert!(!Value::null().py_eq(&ints(&[1])).unwrap());
        assert_eq!(
            ints(&[1]).py_eq(&Value::null()).unwrap_err().message,
            "cannot equate Array[Int]+ [1] with None None"
        );
    }

    #[test]
    fn json() {
        let map = Value::map(
            Type::float(),
            Type::int(),
            vec![
                (Value::float(1.0), Value::int(1)),
                (Value::float(1.0000001), Value::int(2)),
            ],
        );
        assert_eq!(
            map.to_json().unwrap_err().message,
            "cannot write Map[Float,Int] to JSON; colliding string key \"1.000000\""
        );
        let v = Value::from_json(
            &Type::pair(Type::int(), Type::array(Type::file())),
            &Json::loads(r#"{"Left": 1, "right": ["a//b"]}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(v.py_str(), "(1,[\"a/b\"])");
    }
}
