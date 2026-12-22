//! WDL data types as the type checker sees them, ported from miniwdl's `WDL.Type`.
//!
//! Coercion rules, equality and the error messages they produce follow miniwdl
//! 1.15 exactly, including its quirks.

use std::cell::{Ref, RefCell};
use std::fmt;
use std::rc::Rc;

/// A WDL type. Two types are equal when they print the same, as in miniwdl.
#[derive(Debug, Clone)]
pub struct Type {
    pub kind: Kind,
    /// The `?` quantifier. For [`Kind::Any`] this marks the type of `None`.
    pub optional: bool,
}

#[derive(Debug, Clone)]
pub enum Kind {
    /// Unknown type, e.g. the item type of `[]` or the result of `read_json()`.
    Any,
    Boolean,
    Int,
    Float,
    String,
    File,
    Directory,
    Array {
        item: Box<Type>,
        nonempty: bool,
    },
    Map {
        key: Box<Type>,
        value: Box<Type>,
        /// For a `Map[String,_]` literal with only literal keys, the keys (so that
        /// the literal can initialize a struct).
        literal_keys: Option<Rc<Vec<String>>>,
    },
    Pair {
        left: Box<Type>,
        right: Box<Type>,
    },
    /// A struct type, by the name it was referred to and its definition.
    Struct {
        name: String,
        def: Rc<StructDef>,
    },
    /// The type of `object {...}` literals, pending coercion to a struct.
    Object {
        members: ObjectMembers,
    },
}

/// The members of an object type. As in miniwdl, where copies of a type share the
/// dict of members, clones of a type share them, and unifying object types
/// ([`unify`]) updates the members of the types it's given, which shows in later
/// error messages.
#[derive(Debug, Clone)]
pub struct ObjectMembers(Rc<RefCell<Vec<(String, Type)>>>);

impl FromIterator<(String, Type)> for ObjectMembers {
    fn from_iter<I: IntoIterator<Item = (String, Type)>>(iter: I) -> ObjectMembers {
        ObjectMembers::new(iter.into_iter().collect())
    }
}

impl ObjectMembers {
    pub fn new(members: Vec<(String, Type)>) -> ObjectMembers {
        ObjectMembers(Rc::new(RefCell::new(members)))
    }

    pub fn get(&self) -> Ref<'_, Vec<(String, Type)>> {
        self.0.borrow()
    }

    /// Set a member's type, adding the member if it's new.
    fn set(&self, name: &str, ty: Type) {
        let mut members = self.0.borrow_mut();
        match members.iter_mut().find(|(n, _)| n == name) {
            Some((_, t)) => *t = ty,
            None => members.push((name.to_string(), ty)),
        }
    }
}

/// Members of a struct type, in declaration order. Two struct types are the same
/// definition when they share this value (`Rc::ptr_eq`), which is how miniwdl tells
/// aliases of an imported struct apart from unrelated structs.
#[derive(Debug)]
pub struct StructDef {
    pub members: Vec<(String, Type)>,
    /// A struct type named outside any document (by `miniwdl eval`), which
    /// miniwdl can't look the members of up: it fails with an assertion when a
    /// check needs them (reported as [`UNRESOLVED_STRUCT`]).
    pub unresolved: bool,
}

/// The explanation of a failed check that needed the members of an unresolved
/// struct type.
pub const UNRESOLVED_STRUCT: &str = "(struct type not resolved)";

impl StructDef {
    pub fn member(&self, name: &str) -> Option<&Type> {
        self.members.iter().find(|(n, _)| n == name).map(|(_, t)| t)
    }

    /// Content hash recognizing equivalent struct types that go by different names.
    pub fn type_id(&self) -> String {
        struct_type_id(&self.members)
    }
}

/// A number for naming a synthesized struct type, counting from 0 in each process
/// as miniwdl's `Value._struct_type_fresh_id` does.
pub fn fresh_struct_id() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// miniwdl's `Type._struct_type_id`.
pub fn struct_type_id(members: &[(String, Type)]) -> String {
    let mut sorted: Vec<&(String, Type)> = members.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let parts: Vec<String> = sorted
        .into_iter()
        .map(|(name, ty)| {
            let s = match &ty.kind {
                Kind::Struct { def, .. } => def.type_id() + if ty.optional { "?" } else { "" },
                _ => ty.to_string(),
            };
            format!("{name} : {s}")
        })
        .collect();
    format!("struct({})", parts.join(", "))
}

/// A failed coercion, with miniwdl's explanation when it gives one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeError(pub Option<String>);

type Check = Result<(), TypeError>;

fn fail() -> Check {
    Err(TypeError(None))
}

impl Type {
    pub fn new(kind: Kind) -> Type {
        Type {
            kind,
            optional: false,
        }
    }

    pub fn any() -> Type {
        Type::new(Kind::Any)
    }
    /// The type of the `None` literal.
    pub fn none() -> Type {
        Type {
            kind: Kind::Any,
            optional: true,
        }
    }
    pub fn boolean() -> Type {
        Type::new(Kind::Boolean)
    }
    pub fn int() -> Type {
        Type::new(Kind::Int)
    }
    pub fn float() -> Type {
        Type::new(Kind::Float)
    }
    pub fn string() -> Type {
        Type::new(Kind::String)
    }
    pub fn file() -> Type {
        Type::new(Kind::File)
    }
    pub fn array(item: Type) -> Type {
        Type::array_of(item, false)
    }
    pub fn array_of(item: Type, nonempty: bool) -> Type {
        Type::new(Kind::Array {
            item: Box::new(item),
            nonempty,
        })
    }
    pub fn map(key: Type, value: Type) -> Type {
        Type::new(Kind::Map {
            key: Box::new(key),
            value: Box::new(value),
            literal_keys: None,
        })
    }
    pub fn pair(left: Type, right: Type) -> Type {
        Type::new(Kind::Pair {
            left: Box::new(left),
            right: Box::new(right),
        })
    }

    /// This type with the `?` quantifier set or cleared.
    pub fn with_optional(&self, optional: bool) -> Type {
        Type {
            kind: self.kind.clone(),
            optional,
        }
    }

    pub fn is_any(&self) -> bool {
        matches!(self.kind, Kind::Any)
    }
    pub fn is_string(&self) -> bool {
        matches!(self.kind, Kind::String)
    }
    pub fn is_array(&self) -> bool {
        matches!(self.kind, Kind::Array { .. })
    }
    /// A non-optional `Any` (not the type of `None`).
    pub fn is_unknown(&self) -> bool {
        self.is_any() && !self.optional
    }

    /// For arrays, the item type.
    pub fn item(&self) -> Option<&Type> {
        match &self.kind {
            Kind::Array { item, .. } => Some(item),
            _ => None,
        }
    }

    pub fn nonempty(&self) -> bool {
        matches!(self.kind, Kind::Array { nonempty: true, .. })
    }

    /// Type parameters: item types of compound types and struct/object members.
    pub fn parameters(&self) -> Vec<Type> {
        match &self.kind {
            Kind::Array { item, .. } => vec![(**item).clone()],
            Kind::Map { key, value, .. } => vec![(**key).clone(), (**value).clone()],
            Kind::Pair { left, right } => vec![(**left).clone(), (**right).clone()],
            Kind::Struct { def, .. } => def.members.iter().map(|(_, t)| t.clone()).collect(),
            Kind::Object { members } => members.get().iter().map(|(_, t)| t.clone()).collect(),
            _ => vec![],
        }
    }

    /// miniwdl's class name, which decides basic compatibility in `Base.check`.
    fn class(&self) -> &'static str {
        match self.kind {
            Kind::Any => "Any",
            Kind::Boolean => "Boolean",
            Kind::Int => "Int",
            Kind::Float => "Float",
            Kind::String => "String",
            Kind::File => "File",
            Kind::Directory => "Directory",
            Kind::Array { .. } => "Array",
            Kind::Map { .. } => "Map",
            Kind::Pair { .. } => "Pair",
            Kind::Struct { .. } => "StructInstance",
            Kind::Object { .. } => "Object",
        }
    }

    /// Whether a value of this type can be used where `rhs` is expected.
    pub fn coerces(&self, rhs: &Type, check_quant: bool) -> bool {
        self.check(rhs, check_quant).is_ok()
    }

    /// `coerces`, explaining why not when miniwdl does.
    pub fn check(&self, rhs: &Type, check_quant: bool) -> Check {
        match (&self.kind, &rhs.kind) {
            (Kind::Any, _) => self.check_optional(rhs, check_quant),
            (Kind::Boolean | Kind::Float | Kind::File | Kind::Directory, Kind::String) => {
                self.check_optional(rhs, check_quant)
            }
            (Kind::Int, Kind::Float | Kind::String) => self.check_optional(rhs, check_quant),
            (Kind::String, Kind::File | Kind::Directory | Kind::Int | Kind::Float) => {
                self.check_optional(rhs, check_quant)
            }
            (Kind::Array { item, .. }, Kind::Array { item: rhs_item, .. }) => {
                item.check(rhs_item, check_quant)?;
                self.check_optional(rhs, check_quant)
            }
            (Kind::Array { item, .. }, Kind::String) => {
                item.check(&Type::string(), true)?;
                self.check_optional(rhs, check_quant)
            }
            (
                Kind::Map { key, value, .. },
                Kind::Map {
                    key: rhs_key,
                    value: rhs_value,
                    ..
                },
            ) => {
                key.check(rhs_key, check_quant)?;
                value.check(rhs_value, check_quant)?;
                self.check_optional(rhs, check_quant)
            }
            (
                Kind::Map {
                    literal_keys: Some(keys),
                    value,
                    ..
                },
                Kind::Struct { .. },
            ) => {
                // struct assignment from a map literal
                let members: Vec<(String, Type)> = keys
                    .iter()
                    .map(|k| (k.clone(), (**value).clone()))
                    .collect();
                check_struct_members(&members, rhs, check_quant)
            }
            (
                Kind::Map {
                    literal_keys: None,
                    key,
                    ..
                },
                Kind::Struct { .. },
            ) if key.is_string() && !key.optional => {
                // a non-literal Map[String,_] may coerce to a struct at runtime
                Ok(())
            }
            (
                Kind::Pair { left, right },
                Kind::Pair {
                    left: rhs_left,
                    right: rhs_right,
                },
            ) => {
                left.check(rhs_left, check_quant)?;
                right.check(rhs_right, check_quant)?;
                self.check_optional(rhs, check_quant)
            }
            (Kind::Struct { name, def }, Kind::Struct { def: rhs_def, .. }) => {
                check_struct_members(&def.members, rhs, check_quant)?;
                let same_members = def.members.len() == rhs_def.members.len()
                    && def.members.iter().all(|(k, _)| rhs_def.member(k).is_some());
                if !same_members {
                    return Err(TypeError(Some(format!(
                        "cannot initialize struct {name} from struct with a different set of members"
                    ))));
                }
                self.check_optional(rhs, check_quant)
            }
            (Kind::Object { members }, _) => match &rhs.kind {
                Kind::Struct { .. } => check_struct_members(&members.get(), rhs, check_quant),
                Kind::Map {
                    key: rhs_key,
                    value: rhs_value,
                    ..
                } => {
                    Type::string().check(rhs_key, true)?;
                    for (_, t) in members.get().iter() {
                        t.check(rhs_value, check_quant)?;
                    }
                    Ok(())
                }
                Kind::Any | Kind::Object { .. } => Ok(()),
                _ => fail(),
            },
            _ => self.check_base(rhs, check_quant),
        }
    }

    /// miniwdl's `Base.check`, for everything not handled by a subclass.
    fn check_base(&self, rhs: &Type, check_quant: bool) -> Check {
        if !check_quant && let Kind::Array { item, .. } = &rhs.kind {
            // coerce T to Array[T]
            match self.check(item, check_quant) {
                Ok(()) => return Ok(()),
                // miniwdl's assertion isn't a failed check
                Err(TypeError(Some(m))) if m == UNRESOLVED_STRUCT => {
                    return Err(TypeError(Some(m)));
                }
                Err(_) => {}
            }
        }
        if self.class() != rhs.class() && !rhs.is_any() {
            return fail();
        }
        self.check_optional(rhs, check_quant)
    }

    fn check_optional(&self, rhs: &Type, check_quant: bool) -> Check {
        if check_quant && self.optional && !rhs.optional && !rhs.is_any() {
            return fail();
        }
        Ok(())
    }

    /// Whether values of the two types can be compared with `==`. Optional
    /// quantifiers are ignored.
    pub fn equatable(&self, rhs: &Type) -> bool {
        self.equatable_(rhs, false)
    }

    fn equatable_(&self, rhs: &Type, compound: bool) -> bool {
        let base = || rhs.is_any() || self.class() == rhs.class();
        match &self.kind {
            Kind::Any => true,
            Kind::Boolean => base(),
            Kind::Float => base() || (!compound && matches!(rhs.kind, Kind::Int)),
            Kind::Int => base() || (!compound && matches!(rhs.kind, Kind::Float)),
            Kind::File | Kind::Directory => base() || (!compound && rhs.is_string()),
            Kind::String => {
                base() || (!compound && matches!(rhs.kind, Kind::File | Kind::Directory))
            }
            Kind::Array { item, .. } => match &rhs.kind {
                Kind::Array { item: rhs_item, .. } => item.equatable_(rhs_item, true),
                _ => false,
            },
            Kind::Map { key, value, .. } => match &rhs.kind {
                Kind::Map {
                    key: rhs_key,
                    value: rhs_value,
                    ..
                } => key.equatable_(rhs_key, true) && value.equatable_(rhs_value, true),
                _ => false,
            },
            Kind::Pair { left, right } => match &rhs.kind {
                Kind::Pair {
                    left: rhs_left,
                    right: rhs_right,
                } => left.equatable_(rhs_left, true) && right.equatable_(rhs_right, true),
                _ => false,
            },
            Kind::Struct { def, .. } => match &rhs.kind {
                Kind::Struct { def: rhs_def, .. } => def.type_id() == rhs_def.type_id(),
                _ => false,
            },
            Kind::Object { .. } => false,
        }
    }

    /// Whether values of the two types can be compared with `<` etc.
    pub fn comparable(&self, rhs: &Type, check_quant: bool) -> bool {
        let primitive = |t: &Type| {
            matches!(
                t.kind,
                Kind::Int | Kind::Float | Kind::String | Kind::Boolean
            )
        };
        if !(primitive(self) && primitive(rhs)) {
            return false;
        }
        if check_quant && (self.optional || rhs.optional) {
            return false;
        }
        let numeric = |t: &Type| matches!(t.kind, Kind::Int | Kind::Float);
        if numeric(self) && numeric(rhs) {
            return true;
        }
        self.class() == rhs.class()
    }
}

/// miniwdl's `_check_struct_members`, shared by Map and Object coercion to a struct.
fn check_struct_members(members: &[(String, Type)], rhs: &Type, check_quant: bool) -> Check {
    let Kind::Struct { name, def } = &rhs.kind else {
        unreachable!("checking members against a non-struct")
    };
    if def.unresolved {
        return Err(TypeError(Some(UNRESOLVED_STRUCT.to_string())));
    }
    let has = |k: &str| members.iter().any(|(n, _)| n == k);
    let mut missing: Vec<&str> = def
        .members
        .iter()
        .filter(|(k, t)| !has(k) && !t.optional)
        .map(|(k, _)| k.as_str())
        .collect();
    if !missing.is_empty() {
        missing.sort();
        return Err(TypeError(Some(format!(
            "missing non-optional member(s) in struct {name}: {}",
            missing.join(" ")
        ))));
    }
    // miniwdl visits the common members in (random) set order; we use the struct's
    for (k, rhs_ty) in &def.members {
        let Some((_, ty)) = members.iter().find(|(n, _)| n == k) else {
            continue;
        };
        if let Err(TypeError(message)) = ty.check(rhs_ty, check_quant) {
            return Err(TypeError(Some(message.unwrap_or_else(|| {
                format!(
                    "type mismatch using {ty} to initialize {rhs_ty} {k} member of struct {name}"
                )
            }))));
        }
    }
    Ok(())
}

impl PartialEq for Type {
    fn eq(&self, other: &Type) -> bool {
        self.to_string() == other.to_string()
    }
}

impl Eq for Type {}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let q = if self.optional { "?" } else { "" };
        match &self.kind {
            Kind::Any => f.write_str(if self.optional { "None" } else { "Any" }),
            Kind::Boolean => write!(f, "Boolean{q}"),
            Kind::Int => write!(f, "Int{q}"),
            Kind::Float => write!(f, "Float{q}"),
            Kind::String => write!(f, "String{q}"),
            Kind::File => write!(f, "File{q}"),
            Kind::Directory => write!(f, "Directory{q}"),
            Kind::Array { item, nonempty } => {
                write!(f, "Array[{item}]{}{q}", if *nonempty { "+" } else { "" })
            }
            Kind::Map { key, value, .. } => write!(f, "Map[{key},{value}]{q}"),
            Kind::Pair { left, right } => write!(f, "Pair[{left},{right}]{q}"),
            Kind::Struct { name, .. } => write!(f, "{name}{q}"),
            Kind::Object { members } => {
                let members = members.get();
                let mut sorted: Vec<&(String, Type)> = members.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                let parts: Vec<String> = sorted
                    .into_iter()
                    .map(|(name, ty)| format!("{name} : {ty}"))
                    .collect();
                write!(f, "object({})", parts.join(", "))
            }
        }
    }
}

/// The common type of `types`, following miniwdl's `Type.unify`: `Any` when there
/// is none, or with `force_string`, `String` if all can be stringified.
pub fn unify(types: &[Type], check_quant: bool, force_string: bool) -> Type {
    if types.is_empty() {
        return Type::any();
    }
    // begin with the first non-String type (almost everything coerces to String);
    // or with --no-quant-check, the first array type (T may be promoted to Array[T])
    let mut t = types
        .iter()
        .find(|t| !matches!(t.kind, Kind::String | Kind::Any))
        .unwrap_or(&types[0]);
    if !check_quant
        && let Some(a) = types
            .iter()
            .find(|a| matches!(&a.kind, Kind::Array { item, .. } if !item.is_any()))
    {
        t = a;
    }
    let mut t = t.clone();

    let mut optional = false;
    let mut all_nonempty = true;
    let mut all_stringifiable = true;
    for t2 in types {
        let t_was_array_any = matches!(&t.kind, Kind::Array { item, .. } if item.is_any());
        match (&mut t.kind, &t2.kind) {
            (Kind::Array { item, .. }, Kind::Array { item: item2, .. }) if !item2.is_any() => {
                **item = unify(
                    &[(**item).clone(), (**item2).clone()],
                    check_quant,
                    force_string,
                );
            }
            (
                Kind::Pair { left, right },
                Kind::Pair {
                    left: left2,
                    right: right2,
                },
            ) => {
                **left = unify(
                    &[(**left).clone(), (**left2).clone()],
                    check_quant,
                    force_string,
                );
                **right = unify(
                    &[(**right).clone(), (**right2).clone()],
                    check_quant,
                    force_string,
                );
            }
            (
                Kind::Map { key, value, .. },
                Kind::Map {
                    key: key2,
                    value: value2,
                    ..
                },
            ) => {
                **key = unify(
                    &[(**key).clone(), (**key2).clone()],
                    check_quant,
                    force_string,
                );
                **value = unify(
                    &[(**value).clone(), (**value2).clone()],
                    check_quant,
                    force_string,
                );
            }
            _ => {}
        }
        if !t_was_array_any && t.parameters().iter().any(Type::is_any) {
            return Type::any();
        }
        if let (Kind::Object { members }, Kind::Object { members: members2 }) = (&t.kind, &t2.kind)
        {
            // unifying object literal types, pending coercion to a struct (which
            // updates the members t shares with the type it was copied from)
            let names: Vec<String> = members2.get().iter().map(|(n, _)| n.clone()).collect();
            for k in names {
                let find = |m: &ObjectMembers| {
                    m.get()
                        .iter()
                        .find(|(n, _)| *n == k)
                        .map(|(_, t)| t.clone())
                };
                let ty2 = find(members2).expect("a member");
                let ty = match find(members) {
                    Some(ty) => unify(&[ty, ty2], true, false),
                    None => ty2.with_optional(true),
                };
                members.set(&k, ty);
            }
        }

        if matches!(t.kind, Kind::Int) && matches!(t2.kind, Kind::Float) {
            t = Type::float();
        }
        if t2.is_string()
            && (!check_quant || !t.is_array())
            && !matches!(t.kind, Kind::Pair { .. } | Kind::Map { .. })
        {
            t = Type::string();
        }
        if !t2.coerces(&Type::string().with_optional(true), check_quant) {
            all_stringifiable = false;
        }

        if t.optional || t2.optional {
            optional = true;
        }
        if (t.is_array() && !t.nonempty()) || (t2.is_array() && !t2.nonempty()) {
            all_nonempty = false;
        }
    }
    if let Kind::Array { nonempty, .. } = &mut t.kind {
        *nonempty = all_nonempty;
    }
    t.optional = optional;

    // check all types are coercible to t
    for t2 in types {
        if !t2.coerces(&t, check_quant) {
            if all_stringifiable && force_string {
                return Type::string().with_optional(optional);
            }
            return Type::any();
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(name: &str, members: Vec<(&str, Type)>) -> Type {
        Type::new(Kind::Struct {
            name: name.into(),
            def: Rc::new(StructDef {
                members: members
                    .into_iter()
                    .map(|(n, t)| (n.to_string(), t))
                    .collect(),
                unresolved: false,
            }),
        })
    }

    #[test]
    fn display() {
        let t = Type::map(
            Type::string(),
            Type::array_of(Type::int().with_optional(true), true),
        );
        assert_eq!(t.to_string(), "Map[String,Array[Int?]+]");
        assert_eq!(Type::none().to_string(), "None");
        assert_eq!(
            Type::new(Kind::Object {
                members: ObjectMembers::new(vec![
                    ("b".into(), Type::int()),
                    ("a".into(), Type::file())
                ])
            })
            .to_string(),
            "object(a : File, b : Int)"
        );
    }

    #[test]
    fn coercions() {
        let int = Type::int();
        let opt_int = int.with_optional(true);
        assert!(int.coerces(&Type::string(), true));
        assert!(int.coerces(&Type::float(), true));
        assert!(!Type::float().coerces(&int, true));
        assert!(!opt_int.coerces(&int, true));
        assert!(opt_int.coerces(&int, false));
        assert!(Type::none().coerces(&opt_int, true));
        assert!(!Type::none().coerces(&int, true));
        // T to Array[T] only without quantifier checks
        assert!(!int.coerces(&Type::array(Type::int()), true));
        assert!(int.coerces(&Type::array(Type::int()), false));
        assert!(Type::array(Type::string()).coerces(&Type::string(), true));
    }

    #[test]
    fn structs() {
        let a = st(
            "A",
            vec![
                ("x", Type::int()),
                ("y", Type::string().with_optional(true)),
            ],
        );
        let b = st("B", vec![("x", Type::int())]);
        assert_eq!(
            b.check(&a, true),
            Err(TypeError(Some(
                "cannot initialize struct B from struct with a different set of members".into()
            )))
        );
        let obj = Type::new(Kind::Object {
            members: ObjectMembers::new(vec![("y".into(), Type::string())]),
        });
        assert_eq!(
            obj.check(&a, true),
            Err(TypeError(Some(
                "missing non-optional member(s) in struct A: x".into()
            )))
        );
        let obj = Type::new(Kind::Object {
            members: ObjectMembers::new(vec![("x".into(), Type::boolean())]),
        });
        assert_eq!(
            obj.check(&a, true),
            Err(TypeError(Some(
                "type mismatch using Boolean to initialize Int x member of struct A".into()
            )))
        );
        assert_eq!(
            a.parameters().len(),
            2,
            "struct members are its type parameters"
        );
    }

    #[test]
    fn unification() {
        let u = |ts: &[Type]| unify(ts, true, false).to_string();
        assert_eq!(u(&[Type::int(), Type::float()]), "Float");
        assert_eq!(u(&[Type::int(), Type::string()]), "String");
        assert_eq!(
            u(&[Type::int(), Type::none()]),
            "Int?",
            "None makes the result optional"
        );
        assert_eq!(
            u(&[
                Type::array_of(Type::int(), true),
                Type::array_of(Type::float(), true)
            ]),
            "Array[Float]+"
        );
        assert_eq!(
            u(&[Type::int(), Type::pair(Type::int(), Type::int())]),
            "Any"
        );
        assert_eq!(
            unify(&[Type::int(), Type::boolean()], true, true).to_string(),
            "String"
        );
    }
}
