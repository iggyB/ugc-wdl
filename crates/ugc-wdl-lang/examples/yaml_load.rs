//! Load YAML documents with `ugc_wdl_lang::yaml::load`, for comparing it with ruamel.yaml:
//! reads a JSON array of strings on standard input and prints a JSON array with,
//! for each, `{"ok": <the object>}` or `{"error": "<class>: <message>"}`.
//!
//! The objects are JSON where they can be (None, booleans, strings and lists),
//! and otherwise `{"tuple": [...]}`, `{"dict": [[key, value], ...]}` (for an
//! ordereddict too), `{"set": [...]}` or `{"type": "<class>", "repr": "<repr>"}`;
//! but a collection that contains itself is `{"recursive": true}`.

use serde_json::{Value, json};
use ugc_wdl_lang::yaml::{Data, Obj, Yaml, load};

struct Recursive;

fn encode(y: &Yaml, obj: Obj, active: &mut Vec<Obj>) -> Result<Value, Recursive> {
    if active.contains(&obj) {
        return Err(Recursive);
    }
    active.push(obj);
    let mut items = |v: &[Obj]| -> Result<Value, Recursive> {
        Ok(Value::Array(
            v.iter()
                .map(|&o| encode(y, o, active))
                .collect::<Result<_, _>>()?,
        ))
    };
    let d = y.get(obj);
    let ans = match d {
        Data::None => Value::Null,
        Data::Bool(b) => json!(b),
        Data::Str(s) => json!(s),
        Data::List(v) => items(v)?,
        Data::Tuple(v) => json!({ "tuple": items(v)? }),
        Data::Set(v) => json!({ "set": items(v)? }),
        Data::Dict(m) | Data::OrderedDict(m) => {
            let mut pairs = Vec::new();
            for &(k, v) in m {
                pairs.push(json!([encode(y, k, active)?, encode(y, v, active)?]));
            }
            json!({ "dict": pairs })
        }
        _ => json!({ "type": d.type_name(), "repr": y.repr(obj) }),
    };
    active.pop();
    Ok(ans)
}

fn main() {
    let docs: Vec<String> =
        serde_json::from_reader(std::io::stdin()).expect("a JSON array of strings");
    let results: Vec<Value> = docs
        .iter()
        .map(|doc| match load(doc) {
            Ok(y) => match encode(&y, y.root(), &mut Vec::new()) {
                Ok(v) => json!({ "ok": v }),
                Err(Recursive) => json!({ "recursive": true }),
            },
            Err(e) => json!({ "error": e.to_string() }),
        })
        .collect();
    println!("{}", Value::Array(results));
}
