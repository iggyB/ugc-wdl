//! A type-checked WDL document: the syntax tree with every declaration's type
//! resolved, every expression typed, and every call bound to its callee
//! (miniwdl's `WDL.Tree` after `load()`).

use std::cell::OnceCell;
use std::rc::Rc;

use crate::ast::{Comment, Meta, PlaceholderOption};
use crate::types::{StructDef, Type};
use crate::{Pos, Version};

/// A typed expression.
#[derive(Debug, Clone)]
pub struct Expr {
    pub pos: Pos,
    pub ty: Type,
    pub kind: ExprKind,
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    Boolean(bool),
    Int(i64),
    Float(f64),
    Null,
    String(StringLit),
    Array(Vec<Expr>),
    Pair(Box<Expr>, Box<Expr>),
    Map(Vec<(Expr, Expr)>),
    /// Struct literal (`type_name` given) or object literal.
    Struct {
        type_name: Option<String>,
        members: Vec<(String, Expr)>,
    },
    IfThenElse(Box<Expr>, Box<Expr>, Box<Expr>),
    /// Function application, including operators (see [`crate::ast::ExprKind::Apply`]).
    Apply {
        function: String,
        args: Vec<Expr>,
    },
    /// A named value: a declaration, a call output (`call.out`), a scatter variable,
    /// or a struct member bound as `decl.member`.
    Ident {
        name: String,
        /// The declaration or call the name refers to (none for scatter variables).
        referee: Option<Referee>,
    },
    /// Member access on a pair or struct value.
    Get {
        base: Box<Expr>,
        member: String,
    },
}

/// The declaration or call an identifier refers to, seeing through scatter and
/// conditional sections (miniwdl's `Ident.referee`, or a `Gather`'s
/// `final_referee`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Referee {
    /// The referee's [`Decl::id`] or [`Call::id`].
    pub id: usize,
    pub pos: Pos,
    /// Whether it's a call (else a declaration).
    pub call: bool,
}

#[derive(Debug, Clone)]
pub struct StringLit {
    pub quote: char,
    /// A WDL 1.2 `<<< >>>` string (see [`crate::ast::StringLit::multiline`]).
    pub multiline: bool,
    pub parts: Vec<StringPart>,
}

#[derive(Debug, Clone)]
pub enum StringPart {
    /// Text as written (escapes not yet decoded).
    Text(String),
    Placeholder(Placeholder),
}

#[derive(Debug, Clone)]
pub struct Placeholder {
    pub pos: Pos,
    pub options: Vec<(String, PlaceholderOption)>,
    pub expr: Box<Expr>,
}

#[derive(Debug, Clone)]
pub struct Command {
    pub pos: Pos,
    pub heredoc: bool,
    pub parts: Vec<StringPart>,
}

#[derive(Debug, Clone)]
pub struct Decl {
    /// Identifies the declaration within its task or workflow (see [`Referee`]).
    pub id: usize,
    pub pos: Pos,
    pub ty: Type,
    pub name: String,
    pub expr: Option<Expr>,
    /// Declared `env` (WDL 1.2 tasks): exported to the command's environment.
    pub env: bool,
}

/// What a task or workflow offers to a caller.
#[derive(Debug, Clone, Default)]
pub struct Interface {
    /// Inputs a call may supply, in order. Names are dotted for inputs of a
    /// workflow's own calls (`call.input`).
    pub available_inputs: Vec<(String, InputDecl)>,
    /// The available inputs a caller must supply.
    pub required_inputs: Vec<(String, InputDecl)>,
    /// Outputs by name, in order.
    pub outputs: Vec<(String, Type)>,
}

impl Interface {
    pub fn input(&self, name: &str) -> Option<&InputDecl> {
        self.available_inputs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, d)| d)
    }
}

#[derive(Debug, Clone)]
pub struct InputDecl {
    pub pos: Pos,
    pub ty: Type,
    /// The declaration's default expression, if any.
    pub default: Option<crate::ast::Expr>,
}

#[derive(Debug)]
pub struct Task {
    pub pos: Pos,
    pub name: String,
    pub inputs: Option<Vec<Decl>>,
    pub postinputs: Vec<Decl>,
    pub command: Command,
    pub outputs: Vec<Decl>,
    pub parameter_meta: Meta,
    pub runtime: Vec<(String, Expr)>,
    pub meta: Meta,
    /// The section `runtime` came from (WDL 1.2 `requirements`, or `runtime`).
    pub runtime_section: Option<crate::ast::RuntimeSection>,
    pub interface: Interface,
    /// Set by [`crate::load`]; see [`Task::digest`].
    pub digest: OnceCell<String>,
}

impl Task {
    /// The content digest that keys the call cache (miniwdl's `Task.digest`).
    pub fn digest(&self) -> &str {
        self.digest.get().expect("digest set when loaded")
    }
}

#[derive(Debug)]
pub struct Workflow {
    pub pos: Pos,
    pub name: String,
    pub inputs: Option<Vec<Decl>>,
    pub body: Vec<WorkflowNode>,
    pub outputs: Option<Vec<Decl>>,
    pub parameter_meta: Meta,
    pub meta: Meta,
    pub interface: Interface,
    /// Whether every call (at any depth) supplies all its required inputs, so the
    /// workflow can itself be called.
    pub complete_calls: bool,
    /// Set by [`crate::load`]; see [`Workflow::digest`].
    pub digest: OnceCell<String>,
}

impl Workflow {
    /// The content digest that keys the call cache (miniwdl's `Workflow.digest`),
    /// which covers the digests of what it calls.
    pub fn digest(&self) -> &str {
        self.digest.get().expect("digest set when loaded")
    }
}

#[derive(Debug)]
pub enum WorkflowNode {
    Decl(Decl),
    Call(Call),
    Scatter(Scatter),
    Conditional(Conditional),
}

#[derive(Debug, Clone)]
pub enum Callee {
    Task(Rc<Task>),
    Workflow(Rc<Workflow>),
}

impl Callee {
    pub fn name(&self) -> &str {
        match self {
            Callee::Task(t) => &t.name,
            Callee::Workflow(w) => &w.name,
        }
    }

    pub fn interface(&self) -> &Interface {
        match self {
            Callee::Task(t) => &t.interface,
            Callee::Workflow(w) => &w.interface,
        }
    }

    pub fn digest(&self) -> &str {
        match self {
            Callee::Task(t) => t.digest(),
            Callee::Workflow(w) => w.digest(),
        }
    }
}

#[derive(Debug)]
pub struct Call {
    /// Identifies the call within its workflow (see [`Referee`]).
    pub id: usize,
    pub pos: Pos,
    pub callee_id: Vec<String>,
    /// The alias, or else the callee's name.
    pub name: String,
    pub inputs: Vec<(String, Expr)>,
    pub after: Vec<String>,
    pub callee: Callee,
}

#[derive(Debug)]
pub struct Scatter {
    pub pos: Pos,
    pub variable: String,
    pub expr: Expr,
    pub body: Vec<WorkflowNode>,
}

#[derive(Debug)]
pub struct Conditional {
    pub pos: Pos,
    pub expr: Expr,
    pub body: Vec<WorkflowNode>,
}

#[derive(Debug)]
pub struct StructTypeDef {
    pub pos: Pos,
    pub name: String,
    pub def: Rc<StructDef>,
    /// For a struct type imported from another document, the index of the import
    /// (in [`Document::imports`]) it came through.
    pub import: Option<usize>,
}

#[derive(Debug)]
pub struct Import {
    pub pos: Pos,
    pub uri: String,
    pub namespace: String,
    pub aliases: Vec<(String, String)>,
    pub doc: Rc<Document>,
}

#[derive(Debug)]
pub struct Document {
    /// The URI or path the document was loaded from, as given.
    pub uri: String,
    /// The absolute path it was read from.
    pub abspath: String,
    pub source: String,
    pub pos: Pos,
    pub version: Version,
    pub declared_version: Option<String>,
    pub imports: Vec<Import>,
    /// Struct types available in the document, including imported ones, in
    /// miniwdl's order (most recently bound first).
    pub struct_typedefs: Vec<StructTypeDef>,
    pub tasks: Vec<Rc<Task>>,
    pub workflow: Option<Rc<Workflow>>,
    pub comments: Vec<Comment>,
}
