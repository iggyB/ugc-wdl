//! Syntax tree of a WDL document, following miniwdl's `WDL.Tree`, `WDL.Expr` and
//! `WDL.Type` as they stand before type checking.

use crate::{Pos, Version};

/// A WDL type as written in a declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct Type {
    pub pos: Pos,
    pub kind: TypeKind,
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeKind {
    Int,
    Float,
    Boolean,
    String,
    File,
    /// `Directory`, in WDL 1.2 and `development` (and miniwdl's downloader
    /// tasks).
    Directory,
    Array {
        item: Box<Type>,
        nonempty: bool,
    },
    Map {
        key: Box<Type>,
        value: Box<Type>,
    },
    Pair {
        left: Box<Type>,
        right: Box<Type>,
    },
    /// Any other name: a struct type, resolved during type checking (including
    /// the legacy `Object`).
    StructInstance(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub pos: Pos,
    pub kind: ExprKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    Boolean(bool),
    Int(i64),
    Float(f64),
    /// `None` (WDL 1.1+)
    Null,
    String(StringLit),
    Array(Vec<Expr>),
    Pair(Box<Expr>, Box<Expr>),
    Map(Vec<(Expr, Expr)>),
    /// Struct literal: `Name { a: 1 }` (1.1+) or `object { a: 1 }` (1.0+), in which
    /// case `type_name` is `None`.
    Struct {
        type_name: Option<String>,
        members: Vec<(String, Expr)>,
    },
    IfThenElse(Box<Expr>, Box<Expr>, Box<Expr>),
    /// Function application. Operators are applications of miniwdl's internal
    /// functions: `_add`, `_sub`, `_mul`, `_div`, `_rem`, `_land`, `_lor`, `_eqeq`,
    /// `_neq`, `_lt`, `_lte`, `_gt`, `_gte`, `_negate` and `_at` (indexing).
    Apply {
        function: String,
        args: Vec<Expr>,
    },
    /// A bare identifier (miniwdl's `Expr.Get` of an `Expr._LeftName`).
    LeftName(String),
    /// A resolved identifier (miniwdl's `Expr.Ident`). The parser produces it only
    /// for the WDL 1.1 call input shorthand `call x { input: y }`.
    Ident(String),
    /// Member access `base.member` (miniwdl's `Expr.Get` with a member).
    GetMember {
        base: Box<Expr>,
        member: String,
    },
}

/// miniwdl's `str()` of an expression, which reconstructs WDL source (as the
/// `run` help shows input defaults).
impl std::fmt::Display for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |items: Vec<String>| items.join(", ");
        match &self.kind {
            ExprKind::Boolean(b) => write!(f, "{b}"),
            ExprKind::Int(i) => write!(f, "{i}"),
            ExprKind::Float(x) => f.write_str(&crate::py::float_repr(*x)),
            ExprKind::Null => f.write_str("None"),
            ExprKind::String(lit) => {
                let (open, close) = lit.delimiters();
                f.write_str(open)?;
                for part in &lit.parts {
                    match part {
                        StringPart::Text(t) => f.write_str(t)?,
                        StringPart::Placeholder(p) => write!(f, "{p}")?,
                    }
                }
                f.write_str(close)
            }
            ExprKind::Array(items) => {
                write!(
                    f,
                    "[{}]",
                    list(items.iter().map(|e| e.to_string()).collect())
                )
            }
            ExprKind::Pair(l, r) => write!(f, "({l}, {r})"),
            ExprKind::Map(items) => {
                let items = items.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                write!(f, "{{{}}}", list(items))
            }
            // (as a map literal, whatever the WDL version)
            ExprKind::Struct { members, .. } => {
                let items = members
                    .iter()
                    .map(|(k, v)| format!("\"{k}\": {v}"))
                    .collect();
                write!(f, "{{{}}}", list(items))
            }
            ExprKind::IfThenElse(c, t, e) => write!(f, "if {c} then {t} else {e}"),
            ExprKind::Apply { function, args } => {
                let args = apply_args(function, args);
                match (infix(function), function.as_str()) {
                    (Some((op, _)), _) => write!(f, "{} {op} {}", args[0], args[1]),
                    (None, "_at") => write!(f, "{}[{}]", args[0], args[1]),
                    (None, "_negate") => write!(f, "!{}", args[0]),
                    (None, _) => write!(f, "{function}({})", args.join(",")),
                }
            }
            ExprKind::LeftName(name) | ExprKind::Ident(name) => f.write_str(name),
            ExprKind::GetMember { base, member } => write!(f, "{base}.{member}"),
        }
    }
}

impl std::fmt::Display for Placeholder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("~{")?;
        for (name, value) in &self.options {
            match value {
                PlaceholderOption::String(s) => write!(f, "{name}=\"{s}\" ")?,
                PlaceholderOption::Int(i) => write!(f, "{name}=\"{i}\" ")?,
                PlaceholderOption::Float(x) => {
                    write!(f, "{name}=\"{}\" ", crate::py::float_repr(*x))?
                }
            }
        }
        write!(f, "{}}}", self.expr)
    }
}

/// An infix operator's symbol and precedence.
fn infix(function: &str) -> Option<(&'static str, u8)> {
    Some(match function {
        "_pow" => ("**", 8),
        "_mul" => ("*", 7),
        "_div" => ("/", 7),
        "_rem" => ("%", 7),
        "_add" | "_interpolation_add" => ("+", 6),
        "_sub" => ("-", 6),
        "_lt" => ("<", 5),
        "_lte" => ("<=", 5),
        "_gt" => (">", 5),
        "_gte" => (">=", 5),
        "_eqeq" => ("==", 4),
        "_neq" => ("!=", 4),
        "_land" => ("&&", 3),
        "_lor" => ("||", 3),
        _ => return None,
    })
}

/// The arguments of an application, parenthesized where miniwdl does
/// (`_add_parentheses`): an if-then-else left of an operator, and applications
/// of lower precedence (which every operator has, as an argument of a function).
fn apply_args(function: &str, args: &[Expr]) -> Vec<String> {
    let precedence = |f: &str| infix(f).map_or(100, |(_, p)| p);
    args.iter()
        .enumerate()
        .map(|(i, arg)| match &arg.kind {
            ExprKind::IfThenElse(..) if i == 0 && infix(function).is_some() => format!("({arg})"),
            ExprKind::Apply { function: f, .. } if precedence(function) > precedence(f) => {
                format!("({arg})")
            }
            _ => arg.to_string(),
        })
        .collect()
}

/// An interpolated string literal. Text parts keep their original escapes, as in
/// miniwdl; decode them with [`crate::escapes::decode_escapes`].
#[derive(Debug, Clone, PartialEq)]
pub struct StringLit {
    /// `"` or `'` (`"` for a multi-line string)
    pub quote: char,
    /// A WDL 1.2 multi-line string, `<<< >>>` (miniwdl's `Expr.MultiLineString`),
    /// which is dedented when evaluated.
    pub multiline: bool,
    pub parts: Vec<StringPart>,
}

impl StringLit {
    /// The delimiters as written.
    pub fn delimiters(&self) -> (&'static str, &'static str) {
        match (self.multiline, self.quote) {
            (true, _) => ("<<<", ">>>"),
            (false, '\'') => ("'", "'"),
            (false, _) => ("\"", "\""),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StringPart {
    Text(String),
    Placeholder(Placeholder),
}

/// `~{expr}` or `${expr}`, optionally with options such as `sep=", "`.
#[derive(Debug, Clone, PartialEq)]
pub struct Placeholder {
    pub pos: Pos,
    pub options: Vec<(String, PlaceholderOption)>,
    pub expr: Box<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlaceholderOption {
    String(String),
    Int(i64),
    Float(f64),
}

/// A task command. Text parts are kept verbatim (no escape processing).
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub pos: Pos,
    /// `true` for `command <<< >>>`, `false` for `command { }`.
    pub heredoc: bool,
    pub parts: Vec<StringPart>,
}

/// A value in a `meta` or `parameter_meta` section (effectively JSON).
#[derive(Debug, Clone, PartialEq)]
pub enum MetaValue {
    Null,
    Boolean(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<MetaValue>),
    Object(Vec<(String, MetaValue)>),
}

pub type Meta = Vec<(String, MetaValue)>;

impl MetaValue {
    /// The value as JSON (miniwdl's `Expr._meta_value_to_json`).
    pub fn to_json(&self) -> crate::json::Json {
        use crate::json::Json;
        match self {
            MetaValue::Null => Json::Null,
            MetaValue::Boolean(b) => Json::Bool(*b),
            MetaValue::Int(i) => Json::Int(*i),
            MetaValue::Float(f) => Json::Float(*f),
            MetaValue::String(s) => Json::Str(s.clone()),
            MetaValue::Array(items) => Json::Array(items.iter().map(MetaValue::to_json).collect()),
            MetaValue::Object(members) => Json::Object(
                members
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_json()))
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decl {
    pub pos: Pos,
    pub ty: Type,
    pub name: String,
    pub expr: Option<Expr>,
    /// Declared `env` in a WDL 1.2 task: exported to the command's environment
    /// (miniwdl's `decor["env"]`).
    pub env: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub pos: Pos,
    pub name: String,
    /// The `input {}` section, if present.
    pub inputs: Option<Vec<Decl>>,
    /// Declarations outside `input {}`.
    pub postinputs: Vec<Decl>,
    pub command: Command,
    pub outputs: Vec<Decl>,
    pub parameter_meta: Meta,
    /// `runtime` (or WDL 1.2 `requirements`) entries in order. A repeated
    /// `runtime` key keeps its first position and its last value, as in miniwdl.
    pub runtime: Vec<(String, Expr)>,
    pub meta: Meta,
    /// The section `runtime` came from, if the task has one.
    pub runtime_section: Option<RuntimeSection>,
}

/// A task's `runtime` or `requirements` section (miniwdl's `runtime_section_name`
/// and `runtime_section_pos`). WDL 1.2 `hints` sections are checked and dropped,
/// as miniwdl does.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeSection {
    pub pos: Pos,
    /// `requirements` (WDL 1.2), else `runtime`.
    pub requirements: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub pos: Pos,
    /// The callee's possibly namespaced name, e.g. `["lib", "align"]`.
    pub callee: Vec<String>,
    pub alias: Option<String>,
    /// Call inputs in order. `call x { input: y }` (WDL 1.1) binds `y` to `Ident(y)`.
    pub inputs: Vec<(String, Expr)>,
    /// Names after `after` (WDL 1.1).
    pub after: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scatter {
    pub pos: Pos,
    pub variable: String,
    pub expr: Expr,
    pub body: Vec<WorkflowNode>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conditional {
    pub pos: Pos,
    pub expr: Expr,
    pub body: Vec<WorkflowNode>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorkflowNode {
    Decl(Decl),
    Call(Call),
    Scatter(Scatter),
    Conditional(Conditional),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Workflow {
    pub pos: Pos,
    pub name: String,
    pub inputs: Option<Vec<Decl>>,
    pub body: Vec<WorkflowNode>,
    pub outputs: Option<Vec<Decl>>,
    pub parameter_meta: Meta,
    pub meta: Meta,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructTypeDef {
    pub pos: Pos,
    pub name: String,
    pub members: Vec<(String, Type)>,
    /// WDL 1.2 struct `parameter_meta` and `meta` sections.
    pub parameter_meta: Option<Meta>,
    pub meta: Option<Meta>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DocImport {
    pub pos: Pos,
    pub uri: String,
    /// The namespace given with `as`, or inferred from the file name.
    pub namespace: String,
    /// `alias Old as New` pairs.
    pub aliases: Vec<(String, String)>,
}

/// A `#` comment, kept for the linter. The text includes any spaces before `#`.
#[derive(Debug, Clone, PartialEq)]
pub struct Comment {
    pub pos: Pos,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub pos: Pos,
    /// The version the document was parsed as.
    pub version: Version,
    /// The text after `version ` on the first line, if the document declares one.
    pub declared_version: Option<String>,
    pub imports: Vec<DocImport>,
    pub structs: Vec<StructTypeDef>,
    pub tasks: Vec<Task>,
    pub workflow: Option<Workflow>,
    pub comments: Vec<Comment>,
}
