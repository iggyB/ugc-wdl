//! Expression type inference, ported from the `_infer_type` methods of miniwdl's
//! `WDL.Expr` classes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::ast;
use crate::env::Bindings;
use crate::error::{Error, ErrorKind, Errors, Multi};
use crate::typed::{Expr, ExprKind, Placeholder, Referee, StringLit, StringPart};
use crate::types::{Kind, StructDef, Type, unify};
use crate::{Pos, Version, stdlib};

/// Names in scope, with their types and what they refer to (scatter variables
/// refer to nothing).
pub(crate) type TypeEnv = Bindings<(Type, Option<Ref>)>;

/// What a name in scope refers to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ref {
    /// The node the name's value comes from, within the task or workflow being
    /// checked: a declaration, a call or a gathered section value.
    pub node: usize,
    /// The declaration or call behind it.
    pub referee: Referee,
}

/// Struct types in scope by name.
pub(crate) type StructTypes = Bindings<Rc<StructDef>>;

pub(crate) struct ExprChecker {
    pub version: Version,
    pub check_quant: bool,
    /// Whether `stdout()`, `stderr()` and `glob()` are available (task outputs).
    pub task_outputs: Cell<bool>,
    /// Referees of the identifiers resolved so far (see [`Self::take_referees`]).
    referees: RefCell<Vec<usize>>,
    /// The first error that stops miniwdl outright (see [`ErrorKind::is_fatal`]).
    pub fatal: RefCell<Option<Error>>,
}

pub(crate) type Result<T> = std::result::Result<T, Errors>;

impl ExprChecker {
    pub fn new(version: Version, check_quant: bool) -> ExprChecker {
        ExprChecker {
            version,
            check_quant,
            task_outputs: Cell::new(false),
            referees: RefCell::new(Vec::new()),
            fatal: RefCell::new(None),
        }
    }

    /// Note an error that stops miniwdl outright, if it's the first.
    pub fn fatal(&self, e: &Error) {
        let mut fatal = self.fatal.borrow_mut();
        if fatal.is_none() {
            *fatal = Some(e.clone());
        }
    }

    /// What the identifiers resolved since the last call refer to.
    pub fn take_referees(&self) -> Vec<usize> {
        std::mem::take(&mut self.referees.borrow_mut())
    }

    /// Infer the type of `e` (miniwdl's `Expr.infer_type`). Struct literals need
    /// `structs`.
    pub fn infer(
        &self,
        e: &ast::Expr,
        env: &TypeEnv,
        structs: Option<&StructTypes>,
    ) -> Result<Expr> {
        use ast::ExprKind as A;
        let ok = |ty: Type, kind: ExprKind| {
            Ok(Expr {
                pos: e.pos,
                ty,
                kind,
            })
        };
        match &e.kind {
            A::Boolean(b) => ok(Type::boolean(), ExprKind::Boolean(*b)),
            A::Int(i) => ok(Type::int(), ExprKind::Int(*i)),
            A::Float(x) => ok(Type::float(), ExprKind::Float(*x)),
            A::Null => ok(Type::none(), ExprKind::Null),
            A::String(s) => {
                let parts = self.string_parts(&s.parts, env, structs)?;
                ok(
                    Type::string(),
                    ExprKind::String(StringLit {
                        quote: s.quote,
                        multiline: s.multiline,
                        parts,
                    }),
                )
            }
            A::Array(items) => {
                let items = self.children(items.iter(), env, structs)?;
                let ty = self.array_type(e.pos, &items)?;
                ok(ty, ExprKind::Array(items))
            }
            A::Pair(a, b) => {
                let mut v = self.children([&**a, &**b], env, structs)?;
                let b = v.pop().unwrap();
                let a = v.pop().unwrap();
                ok(
                    Type::pair(a.ty.clone(), b.ty.clone()),
                    ExprKind::Pair(Box::new(a), Box::new(b)),
                )
            }
            A::Map(entries) => {
                let flat = self.children(entries.iter().flat_map(|(k, v)| [k, v]), env, structs)?;
                let mut it = flat.into_iter();
                let mut pairs = Vec::new();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    pairs.push((k, v));
                }
                let ty = self.map_type(e.pos, entries, &pairs)?;
                ok(ty, ExprKind::Map(pairs))
            }
            A::Struct { type_name, members } => {
                let values = self.children(members.iter().map(|(_, v)| v), env, structs)?;
                let members: Vec<(String, Expr)> =
                    members.iter().map(|(k, _)| k.clone()).zip(values).collect();
                let ty = self.struct_type(e.pos, type_name.as_deref(), &members, structs)?;
                ok(
                    ty,
                    ExprKind::Struct {
                        type_name: type_name.clone(),
                        members,
                    },
                )
            }
            A::IfThenElse(c, a, b) => {
                let mut v = self.children([&**c, &**a, &**b], env, structs)?;
                let b = v.pop().unwrap();
                let a = v.pop().unwrap();
                let c = v.pop().unwrap();
                let ty = self.if_type(e.pos, &c, &a, &b).map_err(|e| vec![e])?;
                ok(
                    ty,
                    ExprKind::IfThenElse(Box::new(c), Box::new(a), Box::new(b)),
                )
            }
            A::Apply { function, args } => {
                let args = self.children(args.iter(), env, structs)?;
                let ty = stdlib::infer_apply(self, function, &args, e.pos).map_err(|e| {
                    if e.kind.is_fatal() {
                        self.fatal(&e);
                    }
                    vec![e]
                })?;
                ok(
                    ty,
                    ExprKind::Apply {
                        function: function.clone(),
                        args,
                    },
                )
            }
            A::LeftName(name) => {
                if env.has_binding(name) {
                    return Ok(self.ident(e.pos, name, env));
                }
                Err(vec![Error::new(
                    ErrorKind::UnknownIdentifier,
                    e.pos,
                    format!("Unknown identifier {name}"),
                )])
            }
            A::Ident(name) => match env.has_binding(name) {
                true => Ok(self.ident(e.pos, name, env)),
                // miniwdl fails with KeyError; call inputs deal with it (see check.rs)
                false => {
                    let e = Error::new(ErrorKind::Internal, e.pos, format!("KeyError: {name}"));
                    self.fatal(&e);
                    Err(vec![e])
                }
            },
            A::GetMember { base, member } => self.get_member(e.pos, base, member, env),
        }
    }

    /// Infer each child expression, collecting all their errors.
    fn children<'e>(
        &self,
        children: impl IntoIterator<Item = &'e ast::Expr>,
        env: &TypeEnv,
        structs: Option<&StructTypes>,
    ) -> Result<Vec<Expr>> {
        let mut errors = Multi::new();
        let mut out = Vec::new();
        for child in children {
            if let Some(e) = errors.try1(self.infer(child, env, structs)) {
                out.push(e);
            }
        }
        errors.finish()?;
        Ok(out)
    }

    pub fn string_parts(
        &self,
        parts: &[ast::StringPart],
        env: &TypeEnv,
        structs: Option<&StructTypes>,
    ) -> Result<Vec<StringPart>> {
        let mut errors = Multi::new();
        let mut out = Vec::new();
        for part in parts {
            match part {
                ast::StringPart::Text(t) => out.push(StringPart::Text(t.clone())),
                ast::StringPart::Placeholder(p) => {
                    if let Some(p) = errors.try1(self.placeholder(p, env, structs)) {
                        out.push(StringPart::Placeholder(p));
                    }
                }
            }
        }
        errors.finish()?;
        Ok(out)
    }

    fn placeholder(
        &self,
        p: &ast::Placeholder,
        env: &TypeEnv,
        structs: Option<&StructTypes>,
    ) -> Result<Placeholder> {
        let expr = self.infer(&p.expr, env, structs)?;
        let has = |k: &str| p.options.iter().any(|(n, _)| n == k);
        let fail = |e: Error| Err(vec![e]);
        if expr.ty.is_array() {
            if !has("sep") {
                return fail(Error::new(
                    ErrorKind::IncompatibleOperand,
                    p.pos,
                    "provide `sep'arator string to interpolate array items",
                ));
            }
        } else if has("sep") {
            return fail(Error::mismatch(
                p.pos,
                &Type::array(Type::any()),
                &expr.ty,
                "command placeholder has 'sep' option for non-Array expression",
            ));
        }
        if has("true") || has("false") {
            if !matches!(expr.ty.kind, Kind::Boolean) {
                return fail(Error::mismatch(
                    p.pos,
                    &Type::boolean(),
                    &expr.ty,
                    "command placeholder 'true' and 'false' options used with non-Boolean expression",
                ));
            }
            if !(has("true") && has("false")) {
                return fail(Error::mismatch(
                    p.pos,
                    &Type::boolean(),
                    &expr.ty,
                    "command placeholder with only one of 'true' and 'false' options",
                ));
            }
        }
        Ok(Placeholder {
            pos: p.pos,
            options: p.options.clone(),
            expr: Box::new(expr),
        })
    }

    fn ident(&self, pos: Pos, name: &str, env: &TypeEnv) -> Expr {
        let (ty, r) = env.resolve(name).expect("resolved identifier");
        if let Some(r) = r {
            self.referees.borrow_mut().push(r.node);
        }
        Expr {
            pos,
            ty: ty.clone(),
            kind: ExprKind::Ident {
                name: name.to_string(),
                referee: r.map(|r| r.referee),
            },
        }
    }

    /// `base.member` (miniwdl's `Expr.Get`): a pair or struct member, or failing
    /// that, a dotted name such as `call.output`.
    fn get_member(&self, pos: Pos, base: &ast::Expr, member: &str, env: &TypeEnv) -> Result<Expr> {
        // miniwdl doesn't pass the struct types along here
        let base = match self.infer(base, env, None) {
            Ok(b) => b,
            Err(errors) if errors.len() == 1 && errors[0].kind == ErrorKind::UnknownIdentifier => {
                let ident = dotted_name(base);
                if ident.is_empty() {
                    return Err(errors);
                }
                let name = format!("{ident}.{member}");
                if !env.has_binding(&name) {
                    let message = match env.has_namespace(&ident) {
                        true => format!("No {member} in namespace {ident}"),
                        false => format!("Unknown identifier {name}"),
                    };
                    return Err(vec![Error::new(ErrorKind::UnknownIdentifier, pos, message)]);
                }
                return Ok(self.ident(pos, &name, env));
            }
            Err(errors) => return Err(errors),
        };
        let fail = |e: Error| Err(vec![e]);
        let no_such_member = || {
            Error::new(
                ErrorKind::NoSuchMember,
                pos,
                format!("No such member '{member}'"),
            )
        };
        let ety = &base.ty;
        if !matches!(ety.kind, Kind::Pair { .. } | Kind::Struct { .. }) {
            return fail(no_such_member());
        }
        if self.check_quant && ety.optional {
            return fail(Error::mismatch(
                base.pos,
                &ety.with_optional(false),
                ety,
                "",
            ));
        }
        let ty = match (&ety.kind, member) {
            (Kind::Pair { left, .. }, "left") => (**left).clone(),
            (Kind::Pair { right, .. }, "right") => (**right).clone(),
            (Kind::Struct { def, .. }, _) if member != "left" && member != "right" => {
                match def.member(member) {
                    Some(t) => t.clone(),
                    None => return fail(no_such_member()),
                }
            }
            _ => return fail(no_such_member()),
        };
        Ok(Expr {
            pos,
            ty,
            kind: ExprKind::Get {
                base: Box::new(base),
                member: member.to_string(),
            },
        })
    }

    fn array_type(&self, pos: Pos, items: &[Expr]) -> Result<Type> {
        if items.is_empty() {
            return Ok(Type::array(Type::any()));
        }
        if items.iter().any(|i| i.ty.is_unknown()) {
            return Ok(Type::array_of(Type::any(), true));
        }
        if items.iter().all(|i| i.ty.is_any()) {
            return Ok(Type::array_of(Type::none(), true));
        }
        let types: Vec<Type> = items.iter().map(|i| i.ty.clone()).collect();
        let item = unify(&types, self.check_quant, true);
        if item.is_unknown() {
            return Err(vec![Error::new(
                ErrorKind::IndeterminateType,
                pos,
                "unable to unify array item types",
            )]);
        }
        Ok(Type::array_of(item, true))
    }

    fn map_type(
        &self,
        pos: Pos,
        entries: &[(ast::Expr, ast::Expr)],
        items: &[(Expr, Expr)],
    ) -> Result<Type> {
        if items.is_empty() {
            return Ok(Type::new(Kind::Map {
                key: Box::new(Type::any()),
                value: Box::new(Type::any()),
                literal_keys: Some(Rc::new(vec![])),
            }));
        }
        let fail = |m: &str| Err(vec![Error::new(ErrorKind::IndeterminateType, pos, m)]);
        let keys: Vec<Type> = items.iter().map(|(k, _)| k.ty.clone()).collect();
        let key = unify(&keys, self.check_quant, false);
        if key.is_any() {
            return fail("unable to unify map key types");
        }
        let values: Vec<Type> = items.iter().map(|(_, v)| v.ty.clone()).collect();
        let value = unify(&values, self.check_quant, true);
        if value.is_any() {
            return fail("unable to unify map value types");
        }
        // Map[String,_] literals with literal keys may initialize structs
        let mut literal_keys = None;
        if key.is_string() && !key.optional {
            let mut keys = Some(Vec::new());
            for (k, _) in entries {
                match (&mut keys, &k.kind) {
                    (Some(keys), ast::ExprKind::String(s))
                        if s.parts.len() == 1 && matches!(s.parts[0], ast::StringPart::Text(_)) =>
                    {
                        let ast::StringPart::Text(t) = &s.parts[0] else {
                            unreachable!()
                        };
                        if !keys.contains(t) {
                            keys.push(t.clone());
                        }
                    }
                    _ => keys = None,
                }
            }
            literal_keys = keys.map(Rc::new);
        }
        Ok(Type::new(Kind::Map {
            key: Box::new(key),
            value: Box::new(value),
            literal_keys,
        }))
    }

    fn struct_type(
        &self,
        pos: Pos,
        type_name: Option<&str>,
        members: &[(String, Expr)],
        structs: Option<&StructTypes>,
    ) -> Result<Type> {
        let object_type = Type::new(Kind::Object {
            members: members
                .iter()
                .map(|(k, v)| (k.clone(), v.ty.clone()))
                .collect(),
        });
        let Some(name) = type_name else {
            return Ok(object_type);
        };
        let def = structs
            .filter(|s| !s.is_empty())
            .and_then(|s| s.resolve(name))
            .cloned();
        let Some(def) = def else {
            return Err(vec![Error::new(
                ErrorKind::InvalidType,
                pos,
                format!("Unknown type {name}"),
            )]);
        };
        let struct_type = Type::new(Kind::Struct {
            name: name.to_string(),
            def: def.clone(),
        });
        if let Err(e) = object_type.check(&struct_type, self.check_quant) {
            return Err(vec![Error::mismatch(
                pos,
                &struct_type,
                &object_type,
                e.0.unwrap_or_default(),
            )]);
        }
        for (member, _) in members {
            if def.member(member).is_none() {
                return Err(vec![Error::mismatch(
                    pos,
                    &struct_type,
                    &object_type,
                    format!("no such member '{member}' in struct {name}"),
                )]);
            }
        }
        Ok(struct_type)
    }

    fn if_type(&self, pos: Pos, c: &Expr, a: &Expr, b: &Expr) -> std::result::Result<Type, Error> {
        if c.ty.to_string() != "Boolean" {
            return Err(Error::mismatch(
                pos,
                &Type::boolean(),
                &c.ty,
                "in if condition",
            ));
        }
        if a.ty.is_unknown() || b.ty.is_unknown() {
            return Ok(Type::any());
        }
        if a.ty.is_any() && b.ty.is_any() {
            return Ok(Type::none());
        }
        let ty = unify(&[a.ty.clone(), b.ty.clone()], self.check_quant, false);
        if ty.is_any() {
            return Err(Error::mismatch(
                pos,
                &a.ty,
                &b.ty,
                "(unable to unify consequent & alternative types)",
            ));
        }
        Ok(ty)
    }

    /// Check that `e` can be used where `expected` is required (miniwdl's
    /// `Expr.typecheck`).
    pub fn typecheck(&self, e: &Expr, expected: &Type) -> std::result::Result<(), Error> {
        if let ExprKind::Array(items) = &e.kind
            && items.is_empty()
            && expected.is_array()
        {
            return Ok(());
        }
        e.ty.check(expected, self.check_quant)
            .map_err(|err| Error::mismatch(e.pos, expected, &e.ty, err.0.unwrap_or_default()))
    }
}

/// miniwdl's `Get._ident`: the dotted name an expression spells, if it's a chain
/// of names and member accesses.
fn dotted_name(e: &ast::Expr) -> String {
    match &e.kind {
        ast::ExprKind::LeftName(n) => n.clone(),
        ast::ExprKind::GetMember { base, member } => {
            let b = dotted_name(base);
            if b.is_empty() {
                b
            } else {
                format!("{b}.{member}")
            }
        }
        _ => String::new(),
    }
}
