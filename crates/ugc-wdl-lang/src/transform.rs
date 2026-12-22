//! Port of miniwdl's `_DocTransformer` (`WDL/_parser.py`): turns the Lark-shaped
//! parse tree into the syntax tree, with the same checks and error messages.
//!
//! [`crate::lalr`] calls [`DocBuilder::tree`] for each tree bottom-up. A failed
//! check becomes a [`V::Err`] that replaces its ancestors, so the error reported is
//! the first one miniwdl's transformer would raise, and a syntax error found later
//! in the parse still takes precedence, as in miniwdl.

use crate::Version;
use crate::ast::*;
use crate::error::{Error, ErrorKind, Pos};
use crate::escapes::decode_escapes;
use crate::lalr::{Builder, Grammar, Token};

/// A transformed node: what miniwdl's transformer methods return.
pub(crate) enum V<'a> {
    Err(Error),
    Token(&'a str, Pos),
    /// A tree the transformer has no method for (the `version` statement, and
    /// the insides of WDL 1.2 `hints` sections).
    Tree,
    Expr(Expr),
    Placeholder(Placeholder),
    /// A decoded `string_literal`.
    Str(String),
    Quant {
        optional: bool,
        nonempty: bool,
    },
    Type(Type),
    Decl(Decl),
    Section(Section),
    /// `object_kv`, `runtime_kv` and `call_input`
    Kv(String, Expr),
    MapKv(Expr, Expr),
    MetaKv(String, MetaValue),
    MetaObject(Meta),
    MetaArray(Vec<MetaValue>),
    PlaceholderOption(String, PlaceholderOption),
    Names(Vec<String>),
    InputColon,
    CallInputs(Vec<(String, Expr)>),
    ImportAlias(String, String),
    Call(Call),
    Scatter(Scatter),
    Conditional(Conditional),
    Task(Task),
    Workflow(Workflow),
    Struct(StructTypeDef),
    Import(DocImport),
    Document(Document),
}

/// The dicts miniwdl's section methods return.
pub(crate) enum Section {
    Inputs(Vec<Decl>),
    NonInputDecl(Decl),
    Command(Command),
    Outputs(Vec<Decl>),
    Meta {
        parameter_meta: bool,
        meta: Meta,
    },
    Runtime(Vec<(String, Expr)>, RuntimeSection),
    /// WDL 1.2 `hints`, which miniwdl checks for duplicates and drops.
    Hints,
}

type Result<T> = std::result::Result<T, Error>;

pub(crate) struct DocBuilder {
    pub version: Version,
    /// Reject keywords used as names, as `_DocTransformer` does; miniwdl's
    /// `parse_expr` uses the plain `_ExprTransformer`, which doesn't.
    pub keywords: bool,
}

impl<'a> Builder<'a> for DocBuilder {
    type Value = V<'a>;

    fn token(&mut self, _grammar: &Grammar, token: Token<'a>) -> V<'a> {
        V::Token(token.text, token.pos)
    }

    fn tree(
        &mut self,
        origin: &'static str,
        name: &'static str,
        mut children: Vec<V<'a>>,
        pos: Option<Pos>,
    ) -> V<'a> {
        if let Some(i) = children.iter().position(|c| matches!(c, V::Err(_))) {
            return children.swap_remove(i);
        }
        // Only a tree without tokens lacks a position, and in WDL 1.0 and 1.1 that is
        // an empty `call_inputs`, whose position isn't used.
        let pos = pos.unwrap_or_default();
        self.transform(origin, name, children, pos)
            .unwrap_or_else(V::Err)
    }
}

// Accessors for child shapes the grammar guarantees.
impl<'a> V<'a> {
    fn token(self) -> (&'a str, Pos) {
        match self {
            V::Token(text, pos) => (text, pos),
            _ => unreachable!("expected a token"),
        }
    }

    fn text(self) -> String {
        self.token().0.to_string()
    }

    fn expr(self) -> Expr {
        match self {
            V::Expr(e) => e,
            _ => unreachable!("expected an expression"),
        }
    }

    fn decl(self) -> Decl {
        match self {
            V::Decl(d) => d,
            _ => unreachable!("expected a declaration"),
        }
    }

    fn kv(self) -> (String, Expr) {
        match self {
            V::Kv(k, v) => (k, v),
            _ => unreachable!("expected a key-value pair"),
        }
    }

    fn workflow_node(self) -> WorkflowNode {
        match self {
            V::Decl(d) => WorkflowNode::Decl(d),
            V::Call(c) => WorkflowNode::Call(c),
            V::Scatter(s) => WorkflowNode::Scatter(s),
            V::Conditional(c) => WorkflowNode::Conditional(c),
            _ => unreachable!("expected a workflow element"),
        }
    }

    fn meta_value(self) -> MetaValue {
        match self {
            V::Expr(e) => match e.kind {
                ExprKind::Null => MetaValue::Null,
                ExprKind::Boolean(b) => MetaValue::Boolean(b),
                ExprKind::Int(i) => MetaValue::Int(i),
                ExprKind::Float(f) => MetaValue::Float(f),
                _ => unreachable!("meta values are literals"),
            },
            V::Str(s) => MetaValue::String(s),
            V::MetaObject(m) => MetaValue::Object(m),
            V::MetaArray(a) => MetaValue::Array(a),
            _ => unreachable!("expected a meta value"),
        }
    }
}

fn expr(pos: Pos, kind: ExprKind) -> V<'static> {
    V::Expr(Expr { pos, kind })
}

fn apply(pos: Pos, function: &str, args: Vec<Expr>) -> V<'static> {
    expr(
        pos,
        ExprKind::Apply {
            function: function.to_string(),
            args,
        },
    )
}

fn syntax(pos: Pos, message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Syntax, pos, message)
}

fn multiple(pos: Pos, message: impl Into<String>) -> Error {
    Error::new(ErrorKind::MultipleDefinitions, pos, message)
}

fn invalid_type(pos: Pos, message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidType, pos, message)
}

fn bad_escape(pos: Pos) -> Error {
    syntax(pos, "Bad escape sequence in string literal")
}

/// `Expr.Placeholder`, which rewrites `_add` to `_interpolation_add` in its
/// expression (`+` with `String?` operands behaves differently in placeholders).
fn placeholder(pos: Pos, options: Vec<(String, PlaceholderOption)>, mut expr: Expr) -> Placeholder {
    rewrite_adds(&mut expr);
    Placeholder {
        pos,
        options,
        expr: Box::new(expr),
    }
}

fn rewrite_adds(e: &mut Expr) {
    match &mut e.kind {
        ExprKind::Apply { function, args } => {
            if function == "_add" {
                *function = "_interpolation_add".to_string();
            }
            args.iter_mut().for_each(rewrite_adds);
        }
        ExprKind::String(s) => {
            for part in &mut s.parts {
                if let StringPart::Placeholder(p) = part {
                    rewrite_adds(&mut p.expr);
                }
            }
        }
        ExprKind::Array(items) => items.iter_mut().for_each(rewrite_adds),
        ExprKind::Pair(a, b) => {
            rewrite_adds(a);
            rewrite_adds(b);
        }
        ExprKind::Map(entries) => {
            for (k, v) in entries {
                rewrite_adds(k);
                rewrite_adds(v);
            }
        }
        ExprKind::Struct { members, .. } => {
            for (_, v) in members {
                rewrite_adds(v);
            }
        }
        ExprKind::IfThenElse(a, b, c) => {
            rewrite_adds(a);
            rewrite_adds(b);
            rewrite_adds(c);
        }
        ExprKind::GetMember { base, .. } => rewrite_adds(base),
        ExprKind::Boolean(_)
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Null
        | ExprKind::LeftName(_)
        | ExprKind::Ident(_) => {}
    }
}

impl DocBuilder {
    fn check_keyword(&self, pos: Pos, name: &str) -> Result<()> {
        if self.keywords && self.version.is_keyword(name) {
            return Err(syntax(pos, format!("unexpected keyword {name}")));
        }
        Ok(())
    }

    fn transform<'a>(
        &self,
        origin: &'static str,
        name: &'static str,
        items: Vec<V<'a>>,
        pos: Pos,
    ) -> Result<V<'a>> {
        let mut items = items;
        Ok(match name {
            // literals
            "boolean_true" => expr(pos, ExprKind::Boolean(true)),
            "boolean_false" => expr(pos, ExprKind::Boolean(false)),
            "null" => expr(pos, ExprKind::Null),
            "int" => {
                let text = items.pop().unwrap().text();
                // Python's int() has no limit; ours does.
                let value = text
                    .parse()
                    .map_err(|_| syntax(pos, format!("integer literal {text} is out of range")))?;
                expr(pos, ExprKind::Int(value))
            }
            "float" => {
                let text = items.pop().unwrap().text();
                let value = text.parse().expect("FLOAT terminals parse as f64");
                expr(pos, ExprKind::Float(value))
            }

            // strings
            "string" => {
                let n = items.len();
                let mut quote = '"';
                let mut multiline = false;
                let mut parts = Vec::new();
                for (i, item) in items.into_iter().enumerate() {
                    match item {
                        V::Token(text, _) => {
                            // validate escape sequences, but keep the originals
                            decode_escapes(text).ok_or_else(|| bad_escape(pos))?;
                            if i == 0 {
                                multiline = text == "<<<";
                                if !multiline {
                                    quote = text.chars().next().unwrap();
                                }
                            } else if i + 1 < n {
                                parts.push(StringPart::Text(text.to_string()));
                            }
                        }
                        V::Placeholder(p) => parts.push(StringPart::Placeholder(p)),
                        // WDL 1.0 strings take a bare expression
                        V::Expr(e) => {
                            parts.push(StringPart::Placeholder(placeholder(e.pos, vec![], e)))
                        }
                        _ => unreachable!("string parts"),
                    }
                }
                // (only the WDL 1.2 grammar has multi-line strings, so miniwdl's
                // check that the version allows them never fails)
                expr(
                    pos,
                    ExprKind::String(StringLit {
                        quote,
                        multiline,
                        parts,
                    }),
                )
            }
            "placeholder_option" => {
                let value = items.pop().unwrap();
                let key = items.pop().unwrap().text();
                if !matches!(key.as_str(), "default" | "false" | "true" | "sep") {
                    return Err(Error::new(
                        ErrorKind::Validation,
                        pos,
                        "unknown placeholder option",
                    ));
                }
                let value = match value {
                    V::Str(s) => PlaceholderOption::String(s),
                    V::Expr(Expr {
                        kind: ExprKind::Int(i),
                        ..
                    }) => PlaceholderOption::Int(i),
                    V::Expr(Expr {
                        kind: ExprKind::Float(f),
                        ..
                    }) => PlaceholderOption::Float(f),
                    _ => unreachable!("placeholder option value"),
                };
                V::PlaceholderOption(key, value)
            }
            "placeholder" => {
                let e = items.pop().unwrap().expr();
                let mut options: Vec<(String, PlaceholderOption)> = Vec::new();
                for item in items {
                    let V::PlaceholderOption(k, v) = item else {
                        unreachable!("placeholder options")
                    };
                    if options.iter().any(|(k2, _)| *k2 == k) {
                        return Err(multiple(pos, "duplicate options in expression placeholder"));
                    }
                    options.push((k, v));
                }
                V::Placeholder(placeholder(pos, options, e))
            }
            "string_literal" => {
                let text = items.pop().unwrap().token().0;
                let body = &text[1..text.len() - 1];
                V::Str(decode_escapes(body).ok_or_else(|| bad_escape(pos))?)
            }

            // expressions
            "array" => expr(
                pos,
                ExprKind::Array(items.into_iter().map(V::expr).collect()),
            ),
            "apply" => {
                let mut items = items.into_iter();
                let function = items.next().unwrap().text();
                expr(
                    pos,
                    ExprKind::Apply {
                        function,
                        args: items.map(V::expr).collect(),
                    },
                )
            }
            "negate" => apply(pos, "_negate", items.into_iter().map(V::expr).collect()),
            "at" => apply(pos, "_at", items.into_iter().map(V::expr).collect()),
            "pair" => {
                let b = items.pop().unwrap().expr();
                let a = items.pop().unwrap().expr();
                expr(pos, ExprKind::Pair(Box::new(a), Box::new(b)))
            }
            "map_kv" => {
                let v = items.pop().unwrap().expr();
                let k = items.pop().unwrap().expr();
                V::MapKv(k, v)
            }
            "map" => expr(
                pos,
                ExprKind::Map(
                    items
                        .into_iter()
                        .map(|kv| match kv {
                            V::MapKv(k, v) => (k, v),
                            _ => unreachable!("map entries"),
                        })
                        .collect(),
                ),
            ),
            "object_kv" => {
                let v = items.pop().unwrap().expr();
                let k = match items.pop().unwrap() {
                    V::Token(text, _) => text.to_string(),
                    V::Str(s) => s,
                    _ => unreachable!("object key"),
                };
                self.check_keyword(pos, &k)?;
                V::Kv(k, v)
            }
            "obj" => {
                let mut items = items.into_iter().peekable();
                let mut type_name = None;
                if let Some(V::Token(..)) = items.peek() {
                    let name = items.next().unwrap().text();
                    if name != "object" {
                        self.check_keyword(pos, &name)?;
                        type_name = Some(name);
                    }
                }
                let mut members: Vec<(String, Expr)> = Vec::new();
                for (k, v) in items.map(V::kv) {
                    if members.iter().any(|(k2, _)| *k2 == k) {
                        return Err(multiple(pos, format!("duplicate keys {k}")));
                    }
                    members.push((k, v));
                }
                expr(pos, ExprKind::Struct { type_name, members })
            }
            "ifthenelse" => {
                let c = items.pop().unwrap().expr();
                let b = items.pop().unwrap().expr();
                let a = items.pop().unwrap().expr();
                expr(
                    pos,
                    ExprKind::IfThenElse(Box::new(a), Box::new(b), Box::new(c)),
                )
            }
            "left_name" => {
                let name = items.pop().unwrap().text();
                // WDL 1.2 allows `task` (as in `task.name`)
                if !(self.version >= Version::V1_2 && name == "task") {
                    self.check_keyword(pos, &name)?;
                }
                expr(pos, ExprKind::LeftName(name))
            }
            "get_name" => {
                let member = items.pop().unwrap().text();
                let base = items.pop().unwrap().expr();
                let allowed = match member.as_str() {
                    "left" | "right" => true,
                    // WDL 1.2 `task.meta` and `task.parameter_meta`
                    "meta" | "parameter_meta" => self.version >= Version::V1_2,
                    _ => false,
                };
                if !allowed {
                    self.check_keyword(pos, &member)?;
                }
                expr(
                    pos,
                    ExprKind::GetMember {
                        base: Box::new(base),
                        member,
                    },
                )
            }
            "land" | "lor" | "add" | "sub" | "pow" | "mul" | "div" | "rem" | "eqeq" | "neq"
            | "lt" | "lte" | "gt" | "gte" => apply(
                pos,
                &format!("_{name}"),
                items.into_iter().map(V::expr).collect(),
            ),

            // types
            "optional" => V::Quant {
                optional: true,
                nonempty: false,
            },
            "nonempty" => V::Quant {
                optional: false,
                nonempty: true,
            },
            "optional_nonempty" => V::Quant {
                optional: true,
                nonempty: true,
            },
            "type" => V::Type(self.ty(items, pos)?),

            // declarations and task sections
            "decl" => {
                let mut items = items.into_iter();
                let V::Type(ty) = items.next().unwrap() else {
                    unreachable!("declaration type")
                };
                let name = items.next().unwrap().text();
                let expr = items.next().map(V::expr);
                self.check_keyword(pos, &name)?;
                V::Decl(Decl {
                    pos,
                    ty,
                    name,
                    expr,
                    env: false,
                })
            }
            "task_env_decl" => {
                let mut d = items.pop().unwrap().decl();
                d.env = !items.is_empty(); // `env`
                V::Decl(d)
            }
            "input_decls" => V::Section(Section::Inputs(items.into_iter().map(V::decl).collect())),
            "noninput_decl" => V::Section(Section::NonInputDecl(items.pop().unwrap().decl())),
            "output_decls" => {
                V::Section(Section::Outputs(items.into_iter().map(V::decl).collect()))
            }
            "command" => {
                let parts = items
                    .into_iter()
                    .map(|item| match item {
                        V::Token(text, _) => StringPart::Text(text.to_string()),
                        V::Placeholder(p) => StringPart::Placeholder(p),
                        _ => unreachable!("command parts"),
                    })
                    .collect();
                V::Section(Section::Command(Command {
                    pos,
                    heredoc: origin == "command2",
                    parts,
                }))
            }
            "meta_kv" => {
                let value = items.pop().unwrap().meta_value();
                let key = items.pop().unwrap().text();
                V::MetaKv(key, value)
            }
            "meta_object" => {
                let mut meta: Meta = Vec::new();
                for item in items {
                    let V::MetaKv(k, v) = item else {
                        unreachable!("meta object entries")
                    };
                    if meta.iter().any(|(k2, _)| *k2 == k) {
                        return Err(multiple(pos, "duplicate keys in meta object"));
                    }
                    meta.push((k, v));
                }
                V::MetaObject(meta)
            }
            "meta_array" => V::MetaArray(items.into_iter().map(V::meta_value).collect()),
            "meta_section" => {
                let V::MetaObject(meta) = items.pop().unwrap() else {
                    unreachable!("meta section body")
                };
                let kind = items.pop().unwrap().token().0;
                V::Section(Section::Meta {
                    parameter_meta: kind == "parameter_meta",
                    meta,
                })
            }
            "runtime_kv" => {
                let v = items.pop().unwrap().expr();
                let k = items.pop().unwrap().text();
                V::Kv(k, v)
            }
            "runtime_section" => {
                // Duplicate keys are allowed: the last value wins, in the first
                // key's place (a Python dict).
                let mut runtime: Vec<(String, Expr)> = Vec::new();
                for (k, v) in items.into_iter().map(V::kv) {
                    match runtime.iter_mut().find(|(k2, _)| *k2 == k) {
                        Some(entry) => entry.1 = v,
                        None => runtime.push((k, v)),
                    }
                }
                V::Section(Section::Runtime(
                    runtime,
                    RuntimeSection {
                        pos,
                        requirements: false,
                    },
                ))
            }
            "requirements_section" => {
                let mut runtime: Vec<(String, Expr)> = Vec::new();
                for (k, v) in items.into_iter().map(V::kv) {
                    if runtime.iter().any(|(k2, _)| *k2 == k) {
                        return Err(multiple(pos, "duplicate keys in requirements section"));
                    }
                    runtime.push((k, v));
                }
                V::Section(Section::Runtime(
                    runtime,
                    RuntimeSection {
                        pos,
                        requirements: true,
                    },
                ))
            }
            "hints_section" => V::Section(Section::Hints),
            "task" => V::Task(self.task(items, pos)?),

            // workflows
            "namespaced_ident" => V::Names(items.into_iter().map(V::text).collect()),
            "call_input" => {
                let mut items = items.into_iter();
                let name = items.next().unwrap().text();
                let value = match items.next() {
                    Some(v) => v.expr(),
                    None => Expr {
                        pos,
                        kind: ExprKind::Ident(name.clone()),
                    },
                };
                V::Kv(name, value)
            }
            "input_colon" => V::InputColon,
            "call_inputs" => {
                let mut items = items.into_iter().peekable();
                if items.peek().is_some() {
                    let input_colon = matches!(items.peek(), Some(V::InputColon));
                    if input_colon {
                        items.next();
                    }
                    if self.version == Version::V1_1 && !input_colon {
                        return Err(syntax(pos, "WDL 1.1 calls require input: keyword"));
                    }
                }
                let mut inputs: Vec<(String, Expr)> = Vec::new();
                for (k, v) in items.map(V::kv) {
                    if inputs.iter().any(|(k2, _)| *k2 == k) {
                        return Err(multiple(pos, format!("duplicate call input '{k}'")));
                    }
                    inputs.push((k, v));
                }
                V::CallInputs(inputs)
            }
            "call" | "call_as" => {
                let mut items = items.into_iter();
                let V::Names(callee) = items.next().unwrap() else {
                    unreachable!("callee")
                };
                let alias = if name == "call_as" {
                    let alias = items.next().unwrap().text();
                    self.check_keyword(pos, &alias)?;
                    Some(alias)
                } else {
                    None
                };
                let mut after = Vec::new();
                let mut inputs = Vec::new();
                for item in items {
                    match item {
                        V::Token(text, _) => after.push(text.to_string()),
                        V::CallInputs(i) => inputs = i,
                        _ => unreachable!("call parts"),
                    }
                }
                V::Call(Call {
                    pos,
                    callee,
                    alias,
                    inputs,
                    after,
                })
            }
            "scatter" => {
                let mut items = items.into_iter();
                let variable = items.next().unwrap().text();
                self.check_keyword(pos, &variable)?;
                let expr = items.next().unwrap().expr();
                V::Scatter(Scatter {
                    pos,
                    variable,
                    expr,
                    body: items.map(V::workflow_node).collect(),
                })
            }
            "conditional" => {
                let mut items = items.into_iter();
                let expr = items.next().unwrap().expr();
                V::Conditional(Conditional {
                    pos,
                    expr,
                    body: items.map(V::workflow_node).collect(),
                })
            }
            "workflow" => V::Workflow(self.workflow(items, pos)?),

            // document
            "struct" => {
                let mut items = items.into_iter();
                let name = items.next().unwrap().text();
                self.check_keyword(pos, &name)?;
                let mut members: Vec<(String, Type)> = Vec::new();
                let mut parameter_meta = None;
                let mut meta = None;
                for item in items {
                    match item {
                        V::Decl(d) => {
                            if members.iter().any(|(k, _)| *k == d.name) {
                                return Err(multiple(
                                    pos,
                                    format!("duplicate struct member '{}'", d.name),
                                ));
                            }
                            members.push((d.name, d.ty));
                        }
                        // WDL 1.2
                        V::Section(Section::Meta {
                            parameter_meta: p,
                            meta: m,
                        }) => {
                            let (slot, what) = if p {
                                (&mut parameter_meta, "parameter_meta")
                            } else {
                                (&mut meta, "meta")
                            };
                            if slot.is_some() {
                                return Err(multiple(
                                    pos,
                                    format!("redundant struct {what} sections"),
                                ));
                            }
                            *slot = Some(m);
                        }
                        _ => unreachable!("struct members"),
                    }
                }
                V::Struct(StructTypeDef {
                    pos,
                    name,
                    members,
                    parameter_meta,
                    meta,
                })
            }
            "import_alias" => {
                let new = items.pop().unwrap().text();
                let old = items.pop().unwrap().text();
                self.check_keyword(pos, &new)?;
                V::ImportAlias(old, new)
            }
            "import_doc" => V::Import(self.import(items, pos)?),
            "document" => V::Document(document(items, pos)?),

            _ => V::Tree,
        })
    }

    fn ty(&self, mut items: Vec<V>, pos: Pos) -> Result<Type> {
        let (mut optional, mut nonempty) = (false, false);
        if items.len() > 1
            && let Some(V::Quant { .. }) = items.last()
        {
            let Some(V::Quant {
                optional: o,
                nonempty: n,
            }) = items.pop()
            else {
                unreachable!()
            };
            (optional, nonempty) = (o, n);
        }
        let mut items = items.into_iter();
        let name = items.next().unwrap().text();
        let mut params = items.map(|v| match v {
            V::Type(t) => Box::new(t),
            _ => unreachable!("type parameters"),
        });
        let (param, param2) = (params.next(), params.next());

        let kind = if name == "Array" {
            let (Some(item), None) = (param, param2) else {
                return Err(invalid_type(pos, "Array must have one type parameter"));
            };
            TypeKind::Array { item, nonempty }
        } else {
            if nonempty {
                return Err(invalid_type(
                    pos,
                    format!("invalid type quantifier(s) for {name}"),
                ));
            }
            let atomic = match name.as_str() {
                "Int" => Some(TypeKind::Int),
                "Float" => Some(TypeKind::Float),
                "Boolean" => Some(TypeKind::Boolean),
                "String" => Some(TypeKind::String),
                "File" => Some(TypeKind::File),
                "Directory" if self.version >= Version::V1_2 => Some(TypeKind::Directory),
                _ => None,
            };
            if let Some(kind) = atomic {
                if param.is_some() || param2.is_some() {
                    return Err(invalid_type(
                        pos,
                        format!("{name} type doesn't accept parameters"),
                    ));
                }
                kind
            } else if name == "Map" || name == "Pair" {
                let (Some(a), Some(b)) = (param, param2) else {
                    return Err(invalid_type(
                        pos,
                        format!("{name} must have two type parameters"),
                    ));
                };
                if name == "Map" {
                    TypeKind::Map { key: a, value: b }
                } else {
                    TypeKind::Pair { left: a, right: b }
                }
            } else {
                if param.is_some() || param2.is_some() {
                    return Err(invalid_type(pos, "Unexpected type parameter(s)"));
                }
                TypeKind::StructInstance(name)
            }
        };
        Ok(Type {
            pos,
            kind,
            optional,
        })
    }

    fn task(&self, items: Vec<V>, pos: Pos) -> Result<Task> {
        let mut items = items.into_iter();
        let name = items.next().unwrap().text();
        let mut inputs = None;
        let mut postinputs = Vec::new();
        let mut command = None;
        let mut outputs = None;
        let mut parameter_meta = None;
        let mut runtime = None;
        let mut meta = None;
        let mut hints = None;
        fn set<T>(slot: &mut Option<T>, value: T, key: &str, pos: Pos) -> Result<()> {
            if slot.is_some() {
                return Err(multiple(pos, format!("redundant {key} sections in task")));
            }
            *slot = Some(value);
            Ok(())
        }
        for item in items {
            let V::Section(section) = item else {
                unreachable!("task sections")
            };
            match section {
                Section::Inputs(d) => set(&mut inputs, d, "inputs", pos)?,
                Section::NonInputDecl(d) => postinputs.push(d),
                Section::Command(c) => set(&mut command, c, "command", pos)?,
                Section::Outputs(d) => set(&mut outputs, d, "outputs", pos)?,
                Section::Meta {
                    parameter_meta: true,
                    meta: m,
                } => set(&mut parameter_meta, m, "parameter_meta", pos)?,
                Section::Meta { meta: m, .. } => set(&mut meta, m, "meta", pos)?,
                Section::Runtime(r, section) => {
                    set(&mut runtime, (r, section), "requirements/runtime", pos)?
                }
                Section::Hints => set(&mut hints, (), "hints", pos)?,
            }
        }
        self.check_keyword(pos, &name)?;
        let (runtime, runtime_section) = match runtime {
            Some((r, section)) => (r, Some(section)),
            None => (vec![], None),
        };
        Ok(Task {
            pos,
            name,
            inputs,
            postinputs,
            command: command.expect("the grammar requires a command"),
            outputs: outputs.unwrap_or_default(),
            parameter_meta: parameter_meta.unwrap_or_default(),
            runtime,
            meta: meta.unwrap_or_default(),
            runtime_section,
        })
    }

    fn workflow(&self, items: Vec<V>, pos: Pos) -> Result<Workflow> {
        let mut items = items.into_iter();
        let name = items.next().unwrap().text();
        let mut inputs = None;
        let mut outputs = None;
        let mut parameter_meta = None;
        let mut meta = None;
        let mut hints = None;
        let mut body = Vec::new();
        fn set<T>(slot: &mut Option<T>, value: T, what: &str, pos: Pos) -> Result<()> {
            if slot.is_some() {
                return Err(multiple(pos, format!("redundant workflow {what} sections")));
            }
            *slot = Some(value);
            Ok(())
        }
        for item in items {
            match item {
                V::Section(Section::Inputs(d)) => set(&mut inputs, d, "input", pos)?,
                V::Section(Section::Outputs(d)) => set(&mut outputs, d, "output", pos)?,
                V::Section(Section::Meta {
                    parameter_meta: true,
                    meta: m,
                }) => set(&mut parameter_meta, m, "parameter_meta", pos)?,
                V::Section(Section::Meta { meta: m, .. }) => set(&mut meta, m, "meta", pos)?,
                V::Section(Section::Hints) => set(&mut hints, (), "hints", pos)?,
                node => body.push(node.workflow_node()),
            }
        }
        self.check_keyword(pos, &name)?;
        Ok(Workflow {
            pos,
            name,
            inputs,
            body,
            outputs,
            parameter_meta: parameter_meta.unwrap_or_default(),
            meta: meta.unwrap_or_default(),
        })
    }

    fn import(&self, items: Vec<V>, pos: Pos) -> Result<DocImport> {
        let mut items = items.into_iter().peekable();
        let V::Str(uri) = items.next().unwrap() else {
            unreachable!("import URI")
        };
        let namespace = match items.peek() {
            Some(V::Token(..)) => items.next().unwrap().text(),
            _ => {
                // infer the namespace from the file name
                let name = uri.rsplit('/').next().unwrap();
                let name = name.split('?').next().unwrap();
                name.split('.').next().unwrap().to_string()
            }
        };
        let valid = namespace
            .bytes()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && namespace
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_');
        if !valid || self.version.is_keyword(&namespace) {
            return Err(syntax(
                pos,
                "declare an import namespace that follows WDL name rules and isn't a language \
                 keyword (import \"filename\" as some_namespace)",
            ));
        }
        let aliases = items
            .map(|item| match item {
                V::ImportAlias(a, b) => (a, b),
                _ => unreachable!("import aliases"),
            })
            .collect();
        Ok(DocImport {
            pos,
            uri,
            namespace,
            aliases,
        })
    }
}

fn document(items: Vec<V>, pos: Pos) -> Result<Document> {
    let mut doc = Document {
        pos,
        version: Version::V1_0,
        declared_version: None,
        imports: vec![],
        structs: vec![],
        tasks: vec![],
        workflow: None,
        comments: vec![],
    };
    for item in items {
        match item {
            V::Task(t) => doc.tasks.push(t),
            V::Workflow(w) => {
                if doc.workflow.is_some() {
                    return Err(multiple(pos, "Document has multiple workflows"));
                }
                doc.workflow = Some(w);
            }
            V::Struct(s) => {
                if doc.structs.iter().any(|s2| s2.name == s.name) {
                    return Err(multiple(pos, format!("multiple structs named {}", s.name)));
                }
                doc.structs.push(s);
            }
            V::Import(i) => doc.imports.push(i),
            V::Tree => {} // the version statement
            _ => unreachable!("document elements"),
        }
    }
    Ok(doc)
}
