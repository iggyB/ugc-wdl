//! Input files as miniwdl reads them: as YAML (JSON is YAML), loaded with
//! ruamel.yaml's safe loader ([`ugc_wdl_lang::yaml`]), whose Python objects
//! `values_from_json` then gives WDL types.
//!
//! The objects JSON has (None, booleans, 64-bit integers, floats, strings, and
//! lists and dicts with string keys) go through [`Value::from_json`], as JSON
//! input does. The others are as miniwdl's `Value.from_json` takes them: big
//! integers are numbers, and the rest (dates, binary, tuples, sets, and dicts
//! with other keys) can't be WDL values, or crash miniwdl.

use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;
use ugc_wdl_lang::typed::InputDecl;
use ugc_wdl_lang::types::{Kind, Type};
use ugc_wdl_lang::value::{EvalError, EvalErrorKind, Value};
use ugc_wdl_lang::yaml::{Data, Int, Obj, Yaml};

use super::error::{Class, RunError};
use super::values::{input_for_key, unknown_pos};

/// How giving a YAML object a WDL type fails.
enum Fail {
    /// miniwdl's `InputError`
    Input(String),
    Eval(EvalError),
    /// Another Python exception: class and message.
    Python(&'static str, String),
}

impl Fail {
    fn is_input(&self) -> bool {
        match self {
            Fail::Input(_) => true,
            Fail::Eval(e) => e.kind == EvalErrorKind::Input,
            Fail::Python(..) => false,
        }
    }
}

/// miniwdl's `values_from_json` for the items of the dict an input file holds.
pub fn values_from_yaml(
    yaml: &Yaml,
    items: &[(Obj, Obj)],
    available: &[(String, InputDecl)],
    namespace: &str,
) -> Result<Env, RunError> {
    let mut ans: Env = Bindings::new();
    for &(k, v) in items {
        // key.startswith("#")
        let key = match yaml.get(k) {
            Data::Str(s) => s.as_str(),
            Data::Bytes(_) => {
                return Err(RunError::new(
                    Class::Other("TypeError"),
                    "startswith first arg must be bytes or a tuple of bytes, not str",
                ));
            }
            d => {
                return Err(RunError::new(
                    Class::Other("AttributeError"),
                    format!(
                        "'{}' object has no attribute 'startswith'",
                        qualified_name(d)
                    ),
                ));
            }
        };
        if key.starts_with('#') {
            continue;
        }
        let (key2, ty) = input_for_key(key, available, namespace)?;
        match from_yaml(&ty, yaml, v) {
            Ok(value) => ans = ans.bind(key2, value),
            Err(Fail::Input(m)) => return Err(RunError::input(format!("{m} (in {key})"))),
            Err(Fail::Eval(e)) if e.kind == EvalErrorKind::Input => {
                return Err(RunError::input(format!("{} (in {key})", e.message)));
            }
            Err(Fail::Eval(e)) => return Err(RunError::from_eval(e, &unknown_pos())),
            Err(Fail::Python(class, m)) => return Err(RunError::new(Class::Other(class), m)),
        }
    }
    Ok(ans)
}

/// The class name Python's messages give for an object (`tp_name`).
fn qualified_name(d: &Data) -> &'static str {
    match d {
        Data::Timestamp(t) if t.time.is_some() => "datetime.datetime",
        Data::Timestamp(_) => "datetime.date",
        d => d.type_name(),
    }
}

/// The object as JSON, if it's one JSON has (and not a structure containing
/// itself).
fn plain(yaml: &Yaml, obj: Obj, active: &mut Vec<Obj>) -> Option<Json> {
    Some(match yaml.get(obj) {
        Data::None => Json::Null,
        Data::Bool(b) => Json::Bool(*b),
        Data::Int(Int::Small(i)) => Json::Int(*i),
        Data::Float(x) => Json::Float(*x),
        Data::Str(s) => Json::Str(s.clone()),
        Data::List(items) if !active.contains(&obj) => {
            active.push(obj);
            let items = items
                .iter()
                .map(|&o| plain(yaml, o, active))
                .collect::<Option<Vec<_>>>();
            active.pop();
            Json::Array(items?)
        }
        Data::Dict(m) | Data::OrderedDict(m) if !active.contains(&obj) => {
            active.push(obj);
            let members = m
                .iter()
                .map(|&(k, v)| match yaml.get(k) {
                    Data::Str(s) => Some((s.clone(), plain(yaml, v, active)?)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>();
            active.pop();
            Json::Object(members?)
        }
        _ => return None,
    })
}

/// miniwdl's `Value.from_json(type, value)`.
fn from_yaml(ty: &Type, yaml: &Yaml, obj: Obj) -> Result<Value, Fail> {
    if let Some(j) = plain(yaml, obj, &mut Vec::new()) {
        return Value::from_json(ty, &j).map_err(Fail::Eval);
    }
    // an object JSON doesn't have, or a collection with one in it
    match (&ty.kind, yaml.get(obj)) {
        (Kind::Any, _) => return infer(yaml, obj, &mut Vec::new()),
        // (no such object is `in [True, False]`)
        (Kind::Int, Data::Int(Int::Big { .. })) => {
            return Err(Fail::Input(py::INT_OVERFLOW.into()));
        }
        (Kind::Float, Data::Int(Int::Big { negative, digits })) => {
            let x: f64 = digits.parse().unwrap_or(f64::INFINITY);
            if x.is_infinite() {
                return Err(Fail::Python(
                    "OverflowError",
                    "int too large to convert to float".into(),
                ));
            }
            return Ok(Value::float(if *negative { -x } else { x }));
        }
        (Kind::Array { item, .. }, Data::List(items)) => {
            let items = items
                .iter()
                .map(|&o| from_yaml(item, yaml, o))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Value::array((**item).clone(), items));
        }
        (Kind::Pair { left, right }, Data::Dict(m) | Data::OrderedDict(m)) => {
            // set(k.lower() for k in value.keys()) == {"left", "right"}
            let mut keys: Vec<Option<String>> = Vec::new();
            for &(k, _) in m {
                keys.push(match yaml.get(k) {
                    Data::Str(s) => Some(s.to_lowercase()),
                    Data::Bytes(_) => None,
                    d => {
                        return Err(Fail::Python(
                            "AttributeError",
                            format!("'{}' object has no attribute 'lower'", qualified_name(d)),
                        ));
                    }
                });
            }
            let mut names: Vec<&str> = keys.iter().map(|k| k.as_deref().unwrap_or("")).collect();
            names.sort_unstable();
            names.dedup();
            if !keys.contains(&None) && names == ["left", "right"] {
                let mut lowered: Vec<(String, Obj)> = Vec::new();
                for (name, &(_, v)) in keys.into_iter().zip(m) {
                    let name = name.unwrap();
                    match lowered.iter_mut().find(|(n, _)| *n == name) {
                        Some(slot) => slot.1 = v,
                        None => lowered.push((name, v)),
                    }
                }
                let get = |name: &str| lowered.iter().find(|(n, _)| n == name).unwrap().1;
                return Ok(Value::pair(
                    (**left).clone(),
                    (**right).clone(),
                    from_yaml(left, yaml, get("left"))?,
                    from_yaml(right, yaml, get("right"))?,
                ));
            }
        }
        _ => {}
    }
    match (&ty.kind, yaml.get(obj)) {
        (Kind::Map { key, value, .. }, Data::Dict(m) | Data::OrderedDict(m))
            if Type::string().coerces(key, true) =>
        {
            let mut entries = Vec::new();
            for &(k, v) in m {
                let Data::Str(k) = yaml.get(k) else {
                    return Err(Fail::Python("AssertionError", String::new()));
                };
                let k = Value::string(k.as_str()).coerce(key).map_err(Fail::Eval)?;
                entries.push((k, from_yaml(value, yaml, v)?));
            }
            Ok(Value::map((**key).clone(), (**value).clone(), entries))
        }
        (Kind::Struct { def, .. }, Data::Dict(m) | Data::OrderedDict(m)) => {
            let has = |name: &str| {
                m.iter()
                    .any(|&(k, _)| matches!(yaml.get(k), Data::Str(s) if s == name))
            };
            for (k, t) in &def.members {
                if !t.optional && !has(k) {
                    return Err(Fail::Input(format!(
                        "initializer for struct {ty} omits required field(s)"
                    )));
                }
            }
            let mut values = Vec::new();
            let mut extra = Vec::new();
            for &(k, v) in m {
                let Data::Str(k) = yaml.get(k) else {
                    return Err(Fail::Python("AssertionError", String::new()));
                };
                let Some(t) = def.member(k) else {
                    extra.push(k.clone());
                    continue;
                };
                match from_yaml(t, yaml, v) {
                    Ok(value) => values.push((k.clone(), value)),
                    Err(e) if e.is_input() => {
                        return Err(Fail::Input(format!(
                            "couldn't initialize struct {ty} {t} {k} from {}",
                            dumps(yaml, v)?
                        )));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(Value::structure(ty.clone(), values, extra))
        }
        _ => Err(Fail::Input(format!(
            "couldn't construct {ty} from {}",
            dumps(yaml, obj)?
        ))),
    }
}

/// miniwdl's `Value._infer_from_json`, for the `Any` type of runtime overrides.
fn infer(yaml: &Yaml, obj: Obj, active: &mut Vec<Obj>) -> Result<Value, Fail> {
    if let Some(j) = plain(yaml, obj, &mut Vec::new()) {
        return Ok(Value::infer_from_json(&j));
    }
    let recursive = || Fail::Python("RecursionError", "maximum recursion depth exceeded".into());
    match yaml.get(obj) {
        Data::Int(Int::Big { .. }) => Err(Fail::Input(py::INT_OVERFLOW.into())),
        Data::List(items) => {
            if active.contains(&obj) {
                return Err(recursive());
            }
            active.push(obj);
            let items = items
                .iter()
                .map(|&o| infer(yaml, o, active))
                .collect::<Result<Vec<_>, _>>()?;
            active.pop();
            Ok(Value::array(Type::any(), items))
        }
        Data::Dict(m) | Data::OrderedDict(m) => {
            if active.contains(&obj) {
                return Err(recursive());
            }
            active.push(obj);
            let mut members = Vec::new();
            for &(k, v) in m {
                let Data::Str(k) = yaml.get(k) else {
                    return Err(Fail::Python("AssertionError", String::new()));
                };
                members.push((k.clone(), infer(yaml, v, active)?));
            }
            active.pop();
            let ty = Type::new(Kind::Object {
                members: members
                    .iter()
                    .map(|(k, v): &(String, Value)| (k.clone(), v.ty()))
                    .collect(),
            });
            Ok(Value::structure(ty, members, vec![]))
        }
        _ => Err(Fail::Input(format!(
            "couldn't construct value from: {}",
            dumps(yaml, obj)?
        ))),
    }
}

/// Python's `json.dumps(value)`, which fails for an object JSON doesn't have
/// (but not a tuple, which is a list) or a structure containing itself.
fn dumps(yaml: &Yaml, obj: Obj) -> Result<String, Fail> {
    fn write(yaml: &Yaml, obj: Obj, markers: &mut Vec<Obj>, out: &mut String) -> Result<(), Fail> {
        let circular = |markers: &mut Vec<Obj>| {
            if markers.contains(&obj) {
                return Err(Fail::Python(
                    "ValueError",
                    "Circular reference detected".into(),
                ));
            }
            markers.push(obj);
            Ok(())
        };
        match yaml.get(obj) {
            Data::None => out.push_str("null"),
            Data::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Data::Int(i) => out.push_str(&i.to_string()),
            Data::Float(x) => out.push_str(&Json::Float(*x).dumps(None)),
            Data::Str(s) => out.push_str(&Json::Str(s.clone()).dumps(None)),
            Data::List(items) | Data::Tuple(items) if items.is_empty() => out.push_str("[]"),
            Data::List(items) | Data::Tuple(items) => {
                circular(markers)?;
                out.push('[');
                for (i, &o) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write(yaml, o, markers, out)?;
                }
                out.push(']');
                markers.pop();
            }
            Data::Dict(m) | Data::OrderedDict(m) if m.is_empty() => out.push_str("{}"),
            Data::Dict(m) | Data::OrderedDict(m) => {
                circular(markers)?;
                out.push('{');
                for (i, &(k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let key = match yaml.get(k) {
                        Data::Str(s) => s.clone(),
                        Data::Float(x) => Json::Float(*x).dumps(None),
                        Data::Bool(b) => b.to_string(),
                        Data::None => "null".into(),
                        Data::Int(i) => i.to_string(),
                        d => {
                            return Err(Fail::Python(
                                "TypeError",
                                format!(
                                    "keys must be str, int, float, bool or None, not {}",
                                    qualified_name(d)
                                ),
                            ));
                        }
                    };
                    out.push_str(&Json::Str(key).dumps(None));
                    out.push_str(": ");
                    write(yaml, v, markers, out)?;
                }
                out.push('}');
                markers.pop();
            }
            d => {
                return Err(Fail::Python(
                    "TypeError",
                    format!("Object of type {} is not JSON serializable", d.type_name()),
                ));
            }
        }
        Ok(())
    }
    let mut out = String::new();
    write(yaml, obj, &mut Vec::new(), &mut out)?;
    Ok(out)
}
