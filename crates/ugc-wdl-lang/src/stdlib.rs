//! Type signatures of the WDL standard library and operators, ported from the
//! `infer_type` methods in miniwdl's `WDL.StdLib`.

use crate::error::{Error, ErrorKind};
use crate::infer::ExprChecker;
use crate::typed::{Expr, ExprKind};
use crate::types::{Kind, StructDef, Type, unify};
use crate::{Pos, Version};

type Result<T> = std::result::Result<T, Error>;

/// Signature of a function with fixed argument and return types (miniwdl's
/// `StaticFunction`). Trailing optional arguments may be omitted.
struct Static {
    args: Vec<Type>,
    ret: Type,
}

fn static_fn(name: &str, version: Version, task_outputs: bool) -> Option<Static> {
    let s = |args: Vec<Type>, ret: Type| Some(Static { args, ret });
    let opt = |t: Type| t.with_optional(true);
    let map_ss = || Type::map(Type::string(), Type::string());
    match name {
        "_negate" => s(vec![Type::boolean()], Type::boolean()),
        "_rem" => s(vec![Type::int(), Type::int()], Type::int()),
        "floor" | "ceil" | "round" => s(vec![Type::float()], Type::int()),
        "sub" => s(
            vec![Type::string(), Type::string(), Type::string()],
            Type::string(),
        ),
        "basename" => s(vec![Type::string(), opt(Type::string())], Type::string()),
        // miniwdl writes Any(optional=True), which is plain Any
        "defined" => s(vec![Type::any()], Type::boolean()),
        "sep" => s(
            vec![Type::string(), Type::array(Type::string())],
            Type::string(),
        ),
        "write_lines" => s(vec![Type::array(Type::string())], Type::file()),
        "write_map" => s(vec![Type::map(Type::any(), Type::any())], Type::file()),
        "write_json" => s(vec![Type::any()], Type::file()),
        "read_int" => s(vec![Type::file()], Type::int()),
        "read_boolean" => s(vec![Type::file()], Type::boolean()),
        "read_string" => s(vec![Type::file()], Type::string()),
        "read_float" => s(vec![Type::file()], Type::float()),
        "read_map" | "read_object" => s(vec![Type::file()], map_ss()),
        "read_lines" => s(vec![Type::file()], Type::array(Type::string())),
        "read_json" => s(vec![Type::file()], Type::any()),
        "read_objects" => s(vec![Type::file()], Type::array(map_ss())),
        "stdout" | "stderr" if task_outputs => s(vec![], Type::file()),
        "glob" if task_outputs => s(vec![Type::string()], Type::array(Type::file())),
        // WDL 1.2
        "find" if version >= Version::V1_2 => {
            s(vec![Type::string(), Type::string()], opt(Type::string()))
        }
        "matches" if version >= Version::V1_2 => {
            s(vec![Type::string(), Type::string()], Type::boolean())
        }
        _ => None,
    }
}

/// The argument types of a function with a fixed signature, as miniwdl's linter
/// looks them up (including the functions only available in task outputs).
pub(crate) fn static_arguments(name: &str, version: Version) -> Option<Vec<Type>> {
    static_fn(name, version, true).map(|s| s.args)
}

/// The argument and return types of a function with a fixed signature, which
/// evaluation coerces arguments and results to.
pub(crate) fn static_signature(
    name: &str,
    version: Version,
    task_outputs: bool,
) -> Option<(Vec<Type>, Type)> {
    static_fn(name, version, task_outputs).map(|s| (s.args, s.ret))
}

/// Whether `name` is one of the functions with polymorphic typing rules.
fn is_special(name: &str, version: Version) -> bool {
    let base = matches!(
        name,
        "_at"
            | "_land"
            | "_lor"
            | "_add"
            | "_interpolation_add"
            | "_sub"
            | "_mul"
            | "_div"
            | "_eqeq"
            | "_neq"
            | "_lt"
            | "_lte"
            | "_gt"
            | "_gte"
            | "length"
            | "write_tsv"
            | "read_tsv"
            | "range"
            | "prefix"
            | "suffix"
            | "size"
            | "select_first"
            | "select_all"
            | "zip"
            | "unzip"
            | "cross"
            | "flatten"
            | "transpose"
    );
    let v1_1 = matches!(
        name,
        "min" | "max" | "quote" | "squote" | "keys" | "as_map" | "as_pairs" | "collect_by_key"
    );
    let v1_2 = matches!(
        name,
        "_pow" | "join_paths" | "contains" | "chunk" | "values" | "contains_key"
    );
    base || (v1_1 && version >= Version::V1_1) || (v1_2 && version >= Version::V1_2)
}

struct Call<'a> {
    ck: &'a ExprChecker,
    name: &'a str,
    args: &'a [Expr],
    pos: Pos,
}

impl Call<'_> {
    fn arity(&self, expected: usize) -> Error {
        Error::new(
            ErrorKind::WrongArity,
            self.pos,
            format!("{} expects {expected} argument(s)", self.name),
        )
    }

    fn arity_is(&self, n: usize) -> Result<()> {
        match self.args.len() == n {
            true => Ok(()),
            false => Err(self.arity(n)),
        }
    }

    fn ty(&self, i: usize) -> &Type {
        &self.args[i].ty
    }

    fn typecheck(&self, i: usize, expected: &Type) -> Result<()> {
        self.ck.typecheck(&self.args[i], expected)
    }

    fn mismatch(&self, i: usize, expected: &Type, note: &str) -> Error {
        Error::mismatch(self.args[i].pos, expected, self.ty(i), note)
    }

    /// miniwdl asserts the number of arguments of operators, so e.g. `_add(1)`
    /// crashes it.
    fn assert_binary(&self) -> Result<()> {
        match self.args.len() == 2 {
            true => Ok(()),
            false => Err(Error::new(
                ErrorKind::Internal,
                self.pos,
                format!("AssertionError: {} expects 2 arguments", self.name),
            )),
        }
    }

    /// An argument that must be a (non-optional) array.
    fn array_arg(&self, i: usize) -> Result<&Type> {
        let t = self.ty(i);
        if !t.is_array() || (self.ck.check_quant && t.optional) {
            return Err(self.mismatch(i, &Type::array(Type::any()), ""));
        }
        Ok(t.item().unwrap())
    }

    fn indeterminate(&self, i: usize, message: &str) -> Error {
        Error::new(ErrorKind::IndeterminateType, self.args[i].pos, message)
    }

    fn v1_2(&self) -> bool {
        self.ck.version >= Version::V1_2
    }

    /// Whether argument `i` is a direct `read_json()` result, whose type is only
    /// known at runtime (which some WDL 1.2 functions allow).
    fn read_json_arg(&self, i: usize) -> bool {
        let t = self.ty(i);
        t.is_any()
            && !t.optional
            && matches!(&self.args[i].kind, ExprKind::Apply { function, .. } if function == "read_json")
            && self.v1_2()
    }

    /// Whether argument `i` is the literal `true` (miniwdl's `Expr.literal`).
    fn literal_true(&self, i: usize) -> bool {
        matches!(self.args[i].kind, ExprKind::Boolean(true))
    }
}

/// miniwdl's `Type.StructInstance("")`, which some messages show as the
/// expected type.
fn any_struct() -> Type {
    Type::new(Kind::Struct {
        name: String::new(),
        def: std::rc::Rc::new(StructDef {
            members: vec![],
            unresolved: true,
        }),
    })
}

/// The result type of applying `function` to `args` (miniwdl's `Expr.Apply`
/// type inference).
pub(crate) fn infer_apply(
    ck: &ExprChecker,
    function: &str,
    args: &[Expr],
    pos: Pos,
) -> Result<Type> {
    let c = Call {
        ck,
        name: function,
        args,
        pos,
    };
    if let Some(sig) = static_fn(function, ck.version, ck.task_outputs.get()) {
        return static_call(&c, &sig);
    }
    if matches!(function, "wdl_version" | "eval_context") {
        // attributes of miniwdl's StdLib object that aren't functions
        return Err(Error::new(
            ErrorKind::Internal,
            pos,
            format!("AssertionError: {function} is not a function"),
        ));
    }
    if !is_special(function, ck.version) {
        return Err(Error::new(
            ErrorKind::NoSuchFunction,
            pos,
            format!("No such function: {function}"),
        ));
    }
    let cq = ck.check_quant;
    match function {
        "_at" => {
            c.assert_binary()?;
            let lhs = &args[0];
            match &lhs.ty.kind {
                Kind::Array { item, .. } => {
                    if matches!(&lhs.kind, ExprKind::Array(items) if items.is_empty()) {
                        return Err(Error::new(
                            ErrorKind::OutOfBounds,
                            pos,
                            "Cannot acess empty array",
                        ));
                    }
                    c.typecheck(1, &Type::int())
                        .map_err(|_| c.mismatch(1, &Type::int(), "Array index"))?;
                    Ok((**item).clone())
                }
                Kind::Map { key, value, .. } => {
                    c.typecheck(1, key)
                        .map_err(|_| c.mismatch(1, key, "Map key"))?;
                    Ok((**value).clone())
                }
                Kind::Any if !lhs.ty.optional => Ok(Type::any()),
                _ => Err(Error::new(ErrorKind::NotAnArray, lhs.pos, "Not an array")),
            }
        }
        "_land" | "_lor" => {
            c.assert_binary()?;
            let op = if function == "_land" { "&&" } else { "||" };
            for arg in args {
                if !matches!(arg.ty.kind, Kind::Boolean) {
                    return Err(Error::new(
                        ErrorKind::IncompatibleOperand,
                        arg.pos,
                        format!("non-Boolean operand to {op}"),
                    ));
                }
                if cq && arg.ty.optional {
                    return Err(Error::new(
                        ErrorKind::IncompatibleOperand,
                        arg.pos,
                        format!("optional Boolean? operand to {op}"),
                    ));
                }
            }
            Ok(Type::boolean())
        }
        "_add" => add(&c),
        "_interpolation_add" => {
            let either_string = args.iter().any(|a| a.ty.is_string());
            let either_optional = args.iter().any(|a| a.ty.optional);
            let stringifiable = args
                .iter()
                .filter(|a| a.ty.coerces(&Type::string().with_optional(true), true))
                .count();
            if either_string && either_optional && stringifiable > 1 {
                return Ok(Type::string().with_optional(true));
            }
            add(&c)
        }
        "_sub" => arithmetic(&c, "-"),
        "_pow" => arithmetic(&c, "**"),
        "_mul" => arithmetic(&c, "*"),
        "_div" => arithmetic(&c, "/"),
        "min" | "max" => arithmetic(&c, function),
        "_eqeq" | "_neq" => {
            c.assert_binary()?;
            if !c.ty(0).equatable(c.ty(1)) {
                return Err(Error::new(
                    ErrorKind::IncompatibleOperand,
                    pos,
                    format!("Cannot test equality of {} and {}", c.ty(0), c.ty(1)),
                ));
            }
            Ok(Type::boolean())
        }
        "_lt" | "_lte" | "_gt" | "_gte" => {
            c.assert_binary()?;
            if !c.ty(0).comparable(c.ty(1), cq) {
                return Err(Error::new(
                    ErrorKind::IncompatibleOperand,
                    pos,
                    format!("Cannot compare {} and {}", c.ty(0), c.ty(1)),
                ));
            }
            Ok(Type::boolean())
        }
        "length" => {
            c.arity_is(1)?;
            let t = c.ty(0);
            let accepted = match c.v1_2() {
                true => matches!(
                    t.kind,
                    Kind::Array { .. } | Kind::Map { .. } | Kind::Object { .. } | Kind::String
                ),
                false => t.is_array(),
            };
            if accepted {
                if cq && t.optional {
                    return Err(c.mismatch(0, &Type::array(Type::any()), ""));
                }
                return Ok(Type::int());
            }
            if c.read_json_arg(0) {
                return Ok(Type::int());
            }
            Err(c.mismatch(
                0,
                &Type::array(Type::any()),
                "length() requires Array, Map, Object, or String",
            ))
        }
        "write_tsv" => {
            if args.is_empty() {
                return Err(c.arity(1));
            }
            if args.len() == 1 {
                if !is_array_array_string(c.ty(0)) {
                    if !c.v1_2() {
                        return Err(c.mismatch(
                            0,
                            &Type::array(Type::array(Type::string())),
                            "for write_tsv argument #1",
                        ));
                    }
                    struct_array(&c)?;
                }
                return Ok(Type::file());
            }
            if args.len() > 3 {
                return Err(c.arity(3));
            }
            if !c.v1_2() {
                return Err(c.arity(1));
            }
            // WDL 1.2: with a header
            if is_array_array_string(c.ty(0)) {
                if args.len() != 3 {
                    return Err(c.arity(3));
                }
                c.typecheck(1, &Type::boolean())?;
                if !c.literal_true(1) {
                    return Err(c.mismatch(
                        1,
                        &Type::boolean(),
                        "write_tsv(Array[Array[String]], Boolean, Array[String]) requires literal true",
                    ));
                }
                c.typecheck(2, &Type::array(Type::string()))?;
            } else {
                struct_array(&c)?;
                c.typecheck(1, &Type::boolean())?;
                if args.len() == 3 {
                    c.typecheck(2, &Type::array(Type::string()))?;
                }
            }
            Ok(Type::file())
        }
        "read_tsv" => {
            if args.is_empty() {
                return Err(c.arity(1));
            }
            c.typecheck(0, &Type::file())?;
            if args.len() == 1 {
                return Ok(Type::array(Type::array(Type::string())));
            }
            if args.len() > 3 {
                return Err(c.arity(3));
            }
            if !c.v1_2() {
                return Err(c.arity(1));
            }
            // WDL 1.2: rows as objects, by the header or the given names
            c.typecheck(1, &Type::boolean())?;
            if args.len() == 2 {
                if !c.literal_true(1) {
                    return Err(c.mismatch(
                        1,
                        &Type::boolean(),
                        "read_tsv(File, Boolean) requires literal true",
                    ));
                }
            } else {
                c.typecheck(2, &Type::array(Type::string()))?;
            }
            Ok(Type::array(Type::map(Type::string(), Type::string())))
        }
        "range" => {
            c.arity_is(1)?;
            c.typecheck(0, &Type::int())?;
            let nonempty = match &args[0].kind {
                ExprKind::Int(i) => *i > 0,
                ExprKind::Apply { function, args } if function == "length" => args
                    .first()
                    .is_some_and(|a| a.ty.is_array() && a.ty.nonempty()),
                _ => false,
            };
            Ok(Type::array_of(Type::int(), nonempty))
        }
        "prefix" | "suffix" => {
            c.arity_is(2)?;
            c.typecheck(0, &Type::string())?;
            c.typecheck(1, &Type::array(Type::string()))?;
            Ok(Type::array_of(Type::string(), c.ty(1).nonempty()))
        }
        "size" => {
            if args.is_empty() {
                return Err(c.arity(1));
            }
            let t = c.ty(0);
            if !size_accepts(t, c.v1_2()) {
                let note = match t.parameters().is_empty() {
                    true => "",
                    false => "size() argument is a compound type lacking any File/Directory",
                };
                return Err(c.mismatch(0, &Type::file().with_optional(true), note));
            }
            if args.len() == 2 {
                if c.ty(1).to_string() != "String" {
                    return Err(c.mismatch(1, &Type::string(), ""));
                }
            } else if args.len() > 2 {
                return Err(c.arity(2));
            }
            Ok(Type::float())
        }
        "select_first" => {
            let max_args = if c.v1_2() { 2 } else { 1 };
            if args.is_empty() || args.len() > max_args {
                return Err(c.arity(max_args));
            }
            let item = c.array_arg(0)?;
            if args.len() == 1 {
                if item.is_any() {
                    return Err(c.indeterminate(0, "can't infer item type of empty array"));
                }
                return Ok(item.with_optional(false));
            }
            // WDL 1.2: with a default
            let default = c.ty(1);
            if cq && default.optional {
                return Err(c.mismatch(
                    1,
                    &default.with_optional(false),
                    "for select_first default argument",
                ));
            }
            if item.is_any() {
                if default.is_any() {
                    return Err(
                        c.indeterminate(1, "can't infer type of select_first default value")
                    );
                }
                return Ok(default.with_optional(false));
            }
            let ret = unify(&[item.with_optional(false), default.clone()], cq, true);
            if ret.is_any() {
                return Err(c.indeterminate(0, "can't infer item type of empty array"));
            }
            let ret = ret.with_optional(false);
            c.typecheck(0, &Type::array(ret.with_optional(true)))?;
            c.typecheck(1, &ret)?;
            Ok(ret)
        }
        "select_all" => {
            c.arity_is(1)?;
            let item = c.array_arg(0)?;
            if item.is_any() {
                return Err(c.indeterminate(0, "can't infer item type of empty array"));
            }
            Ok(Type::array(item.with_optional(false)))
        }
        "zip" | "cross" => {
            c.arity_is(2)?;
            let a = c.array_arg(0)?;
            if a.is_any() {
                return Err(c.indeterminate(0, "can't infer item type of empty array"));
            }
            let b = c.array_arg(1)?;
            if b.is_any() {
                return Err(c.indeterminate(1, "can't infer item type of empty array"));
            }
            let nonempty = c.ty(0).nonempty() && c.ty(1).nonempty();
            Ok(Type::array_of(Type::pair(a.clone(), b.clone()), nonempty))
        }
        "unzip" => {
            c.arity_is(1)?;
            let t = c.ty(0);
            let expected = Type::array(Type::pair(Type::any(), Type::any()));
            let (left, right) = match t.item().map(|i| (&i.kind, i.optional)) {
                Some((Kind::Pair { left, right }, item_optional))
                    if !(cq && (t.optional || item_optional)) =>
                {
                    (left, right)
                }
                _ => return Err(c.mismatch(0, &expected, "")),
            };
            let nonempty = t.nonempty();
            Ok(Type::pair(
                Type::array_of((**left).clone(), nonempty),
                Type::array_of((**right).clone(), nonempty),
            ))
        }
        "flatten" | "transpose" => {
            c.arity_is(1)?;
            c.typecheck(0, &Type::array(Type::any()))?;
            // miniwdl asserts the argument is an array, which Any (or, without
            // quantifier checks, T) needn't be
            let Some(item) = c.ty(0).item() else {
                return Err(Error::new(
                    ErrorKind::Internal,
                    pos,
                    format!("AssertionError: {function} argument is not an array"),
                ));
            };
            if item.is_any() {
                return Ok(Type::array(Type::any()));
            }
            let Some(inner) = item.item().filter(|_| !(cq && item.optional)) else {
                return Err(c.mismatch(0, &Type::array(Type::array(Type::any())), ""));
            };
            Ok(match function {
                "flatten" => Type::array(inner.clone()),
                _ => Type::array(Type::array(inner.clone())),
            })
        }
        "quote" | "squote" => {
            c.arity_is(1)?;
            c.typecheck(0, &Type::array(Type::string()))?;
            Ok(Type::array_of(Type::string(), c.ty(0).nonempty()))
        }
        "keys" => {
            c.arity_is(1)?;
            let t = c.ty(0);
            let any_map = Type::map(Type::any(), Type::any());
            match &t.kind {
                Kind::Map { key, .. } => {
                    if cq && t.optional {
                        return Err(c.mismatch(0, &any_map, ""));
                    }
                    Ok(Type::array((**key).clone()))
                }
                Kind::Struct { .. } | Kind::Object { .. } if !c.v1_2() => Err(c.mismatch(
                    0,
                    &any_map,
                    &format!(
                        "keys() does not accept Struct or Object in WDL version {}",
                        ck.version
                    ),
                )),
                Kind::Struct { .. } | Kind::Object { .. } => {
                    if cq && t.optional {
                        return Err(c.mismatch(0, &any_struct(), ""));
                    }
                    Ok(Type::array(Type::string()))
                }
                _ if c.read_json_arg(0) => Ok(Type::array(Type::string())),
                _ => Err(c.mismatch(0, &any_map, "keys() requires Map, Struct, or Object")),
            }
        }
        "values" => {
            c.arity_is(1)?;
            let t = c.ty(0);
            match &t.kind {
                Kind::Map { value, .. } if !(cq && t.optional) => {
                    Ok(Type::array((**value).clone()))
                }
                _ => Err(c.mismatch(0, &Type::map(Type::any(), Type::any()), "")),
            }
        }
        "contains" => {
            c.arity_is(2)?;
            let item = c.array_arg(0)?;
            if !item.is_any() {
                let elem = c.ty(1);
                if !elem.equatable(item) {
                    return Err(c.mismatch(1, item, "for contains() element argument"));
                }
                if !item.optional && elem.optional {
                    return Err(c.mismatch(
                        1,
                        item,
                        "for contains() element argument - cannot check optional value in non-optional array",
                    ));
                }
            }
            Ok(Type::boolean())
        }
        "chunk" => {
            c.arity_is(2)?;
            let item = c.array_arg(0)?.clone();
            c.typecheck(1, &Type::int())?;
            Ok(Type::array(Type::array_of(item, true)))
        }
        "contains_key" => {
            c.arity_is(2)?;
            contains_key(&c)?;
            Ok(Type::boolean())
        }
        "join_paths" => {
            if !matches!(args.len(), 1 | 2) {
                return Err(c.arity(2));
            }
            if args.len() == 1 {
                c.typecheck(0, &Type::array_of(Type::string(), true))?;
            } else {
                c.typecheck(0, &Type::new(Kind::Directory))?;
                if c.typecheck(1, &Type::string()).is_err()
                    && c.typecheck(1, &Type::array_of(Type::string(), true))
                        .is_err()
                {
                    return Err(c.mismatch(
                        1,
                        &Type::any(),
                        "join_paths() argument #2 expects String or Array[String]+",
                    ));
                }
            }
            Ok(Type::string())
        }
        "as_pairs" => {
            c.arity_is(1)?;
            let t = c.ty(0);
            match &t.kind {
                Kind::Map { key, value, .. } if !(cq && t.optional) => {
                    Ok(Type::array(Type::pair((**key).clone(), (**value).clone())))
                }
                _ => Err(c.mismatch(0, &Type::map(Type::any(), Type::any()), "")),
            }
        }
        "collect_by_key" | "as_map" => {
            c.arity_is(1)?;
            let t = c.ty(0);
            let (left, right) = match t.item().map(|i| (&i.kind, i.optional)) {
                Some((Kind::Pair { left, right }, item_optional))
                    if !(cq && (t.optional || item_optional)) =>
                {
                    (left, right)
                }
                _ => {
                    return Err(c.mismatch(
                        0,
                        &Type::array(Type::pair(Type::any(), Type::any())),
                        "",
                    ));
                }
            };
            Ok(match function {
                "collect_by_key" => Type::map((**left).clone(), Type::array((**right).clone())),
                _ => Type::map((**left).clone(), (**right).clone()),
            })
        }
        _ => unreachable!("unhandled function {function}"),
    }
}

fn static_call(c: &Call, sig: &Static) -> Result<Type> {
    let mut min_args = sig.args.len();
    for t in sig.args.iter().rev() {
        if !t.optional {
            break;
        }
        min_args -= 1;
    }
    if c.args.len() > sig.args.len() || c.args.len() < min_args {
        return Err(c.arity(sig.args.len()));
    }
    for (i, expected) in sig.args.iter().enumerate().take(c.args.len()) {
        if c.typecheck(i, expected).is_err() {
            return Err(c.mismatch(i, expected, &format!("for {} argument #{}", c.name, i + 1)));
        }
    }
    Ok(sig.ret.clone())
}

/// `-`, `*`, `/`, `min` and `max` (miniwdl's `_ArithmeticOperator`).
fn arithmetic(c: &Call, op: &str) -> Result<Type> {
    c.assert_binary()?;
    let is_float = |t: &Type| matches!(t.kind, Kind::Float);
    let rt = match is_float(c.ty(0)) || is_float(c.ty(1)) {
        true => Type::float(),
        false => Type::int(),
    };
    if c.typecheck(0, &rt).is_err() || c.typecheck(1, &rt).is_err() {
        return Err(Error::new(
            ErrorKind::IncompatibleOperand,
            c.pos,
            format!("Non-numeric operand to {op} operator"),
        ));
    }
    Ok(rt)
}

/// `+`, which also concatenates strings.
fn add(c: &Call) -> Result<Type> {
    c.assert_binary()?;
    let other = if c.ty(0).is_string() {
        c.ty(1)
    } else if c.ty(1).is_string() {
        c.ty(0)
    } else {
        return arithmetic(c, "+");
    };
    if !other.coerces(&Type::string(), c.ck.check_quant) {
        return Err(Error::new(
            ErrorKind::IncompatibleOperand,
            c.pos,
            format!("Cannot add/concatenate {} and {}", c.ty(0), c.ty(1)),
        ));
    }
    Ok(Type::string())
}

/// `write_tsv()` of an array of structs (WDL 1.2).
fn struct_array(c: &Call) -> Result<()> {
    let t = c.ty(0);
    let expected = Type::array(Type::array(Type::string()));
    let def = match t.item().map(|i| &i.kind) {
        Some(Kind::Struct { def, .. }) if !def.unresolved => def,
        _ => {
            return Err(c.mismatch(
                0,
                &expected,
                "write_tsv requires Array[Array[String]] or Array[Struct]",
            ));
        }
    };
    for (_, member) in &def.members {
        if !member.coerces(&Type::string(), true) {
            return Err(c.mismatch(
                0,
                &expected,
                "write_tsv requires struct members coercible to String",
            ));
        }
    }
    Ok(())
}

/// `contains_key()` (WDL 1.2), on a map, struct or object, with a key or a path
/// of keys.
fn contains_key(c: &Call) -> Result<()> {
    let (coll, key) = (c.ty(0), c.ty(1));
    let cq = c.ck.check_quant;
    let any_map = Type::map(Type::any(), Type::any());
    let key_path = || -> Result<()> {
        match key.item() {
            Some(item) if item.is_string() => Ok(()),
            _ => Err(c.mismatch(
                1,
                &Type::array(Type::string()),
                "for contains_key() nested key path",
            )),
        }
    };
    match &coll.kind {
        Kind::Map { key: map_key, .. } => {
            if cq && coll.optional {
                return Err(c.mismatch(0, &any_map, ""));
            }
            if key.is_array() {
                key_path()?;
                if !map_key.is_string() {
                    return Err(c.mismatch(
                        0,
                        &Type::map(Type::string(), Type::any()),
                        "for contains_key() with nested keys, Map must have String keys",
                    ));
                }
            } else if !key.equatable(map_key) || (cq && key.optional && !map_key.optional) {
                return Err(c.mismatch(1, map_key, "for contains_key() key argument"));
            }
            Ok(())
        }
        Kind::Struct { .. } | Kind::Object { .. } => {
            if cq && coll.optional {
                return Err(c.mismatch(0, &any_struct(), ""));
            }
            if key.is_array() {
                return key_path();
            }
            if !key.is_string() {
                return Err(c.mismatch(1, &Type::string(), "for contains_key() key argument"));
            }
            Ok(())
        }
        _ if coll.is_unknown()
            && matches!(&c.args[0].kind, ExprKind::Apply { function, .. } if function == "read_json") =>
        {
            if key.is_array() {
                return key_path();
            }
            if !key.is_string() {
                return Err(c.mismatch(
                    1,
                    &Type::string(),
                    "for contains_key() key must be String or Array[String]",
                ));
            }
            Ok(())
        }
        _ => Err(c.mismatch(
            0,
            &any_map,
            "contains_key() requires Map, Struct, or Object",
        )),
    }
}

fn is_array_array_string(t: &Type) -> bool {
    t.item()
        .and_then(Type::item)
        .is_some_and(|i| i.coerces(&Type::string(), true))
}

/// Argument types `size()` accepts: before WDL 1.2, files and arrays of files,
/// and in WDL 1.2, any type with files or directories in it.
fn size_accepts(t: &Type, v1_2: bool) -> bool {
    if t.is_any() {
        return false;
    }
    if v1_2 && contains_paths(t) {
        return true;
    }
    let file = Type::file().with_optional(true);
    if t.coerces(&file, true) {
        return true;
    }
    match t.item() {
        Some(item) if !t.optional => !item.is_any() && item.coerces(&file, true),
        _ => false,
    }
}

/// Whether a type has `File` or `Directory` in it (miniwdl's
/// `_Size._type_contains_paths`).
pub(crate) fn contains_paths(t: &Type) -> bool {
    match t.kind {
        Kind::Any => false,
        Kind::File | Kind::Directory => true,
        _ => t.parameters().iter().any(contains_paths),
    }
}
