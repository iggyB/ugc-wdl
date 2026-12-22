//! Lint warnings about type-checked documents, ported from miniwdl's `WDL.Lint`:
//! the same linters, with the same messages and positions, found in the same order,
//! and suppressed by the same comments.
//!
//! Each warning belongs to the node miniwdl attaches it to (a document, task,
//! workflow, declaration, call, scatter or conditional; warnings about an
//! expression belong to the nearest of those around it), which is where `check`
//! shows it in its outline.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command as Process;

use crate::ast::MetaValue;
use crate::eval::string_literal;
use crate::py;
use crate::stdlib;
use crate::typed::{
    Call, Command, Conditional, Decl, Document, Expr, ExprKind, Placeholder, Scatter, StringPart,
    Task, Workflow, WorkflowNode,
};
use crate::types::{Kind, Type};
use crate::{Pos, Version};

/// A lint warning.
#[derive(Debug, Clone, PartialEq)]
pub struct Lint {
    pub pos: Pos,
    /// The linter that found it, e.g. `UnusedDeclaration`.
    pub linter: &'static str,
    pub message: String,
    /// Whether a comment suppresses it: one containing `!` and the linter's name,
    /// on the first or last line of the warning's position, or alone on the line
    /// after either.
    pub suppressed: bool,
}

/// The lint warnings about a document and the documents it imports.
#[derive(Debug, Default)]
pub struct Lints {
    nodes: HashMap<*const (), Vec<Lint>>,
}

impl Lints {
    /// The warnings about `node` (a [`Document`], [`Task`], [`Workflow`], [`Decl`],
    /// [`Call`], [`Scatter`] or [`Conditional`] of the linted document), in the order
    /// they were found.
    pub fn of<T>(&self, node: &T) -> &[Lint] {
        self.nodes.get(&key(node)).map_or(&[], Vec::as_slice)
    }
}

fn key<T>(node: &T) -> *const () {
    (node as *const T).cast()
}

/// Where miniwdl's linter fails with a Python exception, which it does in a few
/// cases (a `KeyError`); `check` then fails too.
#[derive(Debug, Clone, PartialEq)]
pub struct LintFailure {
    /// The URI of the document being linted.
    pub uri: String,
    /// The node being linted.
    pub pos: Pos,
    pub message: String,
}

/// Whether the `shellcheck` program is on the `PATH`, for [`lint`] to check task
/// commands with.
pub fn shellcheck_available() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| is_executable(&dir.join("shellcheck")))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Lint a loaded document and its imports (miniwdl's `WDL.Lint.lint`). With
/// `shellcheck`, task commands are checked by running the `shellcheck` program.
pub fn lint(doc: &Document, shellcheck: bool) -> Result<Lints> {
    let mut linter = Linter {
        lints: HashMap::new(),
        shellcheck: shellcheck.then(|| shellcheck_tasks(doc)),
    };
    linter.document(doc)?;
    linter.file_coercion_document(doc)?;
    Ok(Lints {
        nodes: linter.lints,
    })
}

type Result<T> = std::result::Result<T, LintFailure>;

/// A document being linted.
struct DocCx<'a> {
    doc: &'a Document,
    lines: Vec<&'a str>,
    /// The comment on each line, if any.
    comments: Vec<Option<&'a str>>,
    /// The imports the document uses something from (by index).
    imports_used: HashSet<usize>,
}

impl<'a> DocCx<'a> {
    fn new(doc: &'a Document) -> Result<DocCx<'a>> {
        let lines: Vec<&str> = doc.source.split('\n').collect();
        let mut comments = vec![None; lines.len()];
        for c in &doc.comments {
            if let Some(slot) = comments.get_mut(c.pos.line as usize - 1) {
                *slot = Some(c.text.as_str());
            }
        }
        let imports_used = imports_used(doc).map_err(|(pos, message)| LintFailure {
            uri: doc.uri.clone(),
            pos,
            message,
        })?;
        Ok(DocCx {
            doc,
            lines,
            comments,
            imports_used,
        })
    }

    fn version(&self) -> Version {
        self.doc.version
    }

    /// The directory of the document, ending with `/`, if it's a local file
    /// (miniwdl's `SourceNode.source_dir`).
    fn source_dir(&self) -> String {
        let source = &self.doc.abspath;
        if !source.starts_with('/') {
            return String::new();
        }
        py::join(&py::abspath(py::dirname(source)), "")
    }

    fn failure(&self, pos: Pos, message: String) -> LintFailure {
        LintFailure {
            uri: self.doc.uri.clone(),
            pos,
            message,
        }
    }

    /// Whether a comment suppresses `linter`'s warning at `pos`.
    fn suppressed(&self, linter: &str, pos: Pos) -> bool {
        let tag = format!("!{linter}");
        let n = self.comments.len() as i64;
        let mut suppressed = false;
        for line in [pos.line as i64, pos.end_line as i64] {
            // the comment on the line (Python indexing, so line 0 is the last line)
            let i = if line >= 1 { line - 1 } else { n + line - 1 };
            if let Some(Some(c)) = usize::try_from(i).ok().and_then(|i| self.comments.get(i))
                && c.contains(&tag)
            {
                suppressed = true;
            }
            // or a comment alone on the next line
            if line < n
                && let Some(c) = self.comments[line as usize]
                && c.contains(&tag)
                && py::strip(c) == py::strip(self.lines[line as usize])
            {
                suppressed = true;
            }
        }
        suppressed
    }
}

/// The task or workflow being linted.
#[derive(Clone, Copy)]
enum Exe<'a> {
    Task(&'a Task),
    Workflow(&'a Workflow),
}

struct ExeCx<'a> {
    exe: Exe<'a>,
    /// The declarations and calls that identifiers refer to (by id).
    referenced: HashSet<usize>,
}

impl<'a> ExeCx<'a> {
    fn new(exe: Exe<'a>) -> ExeCx<'a> {
        let mut referenced = HashSet::new();
        let mut note = |e: &Expr| {
            visit_exprs(e, &mut |e| {
                if let ExprKind::Ident {
                    referee: Some(r), ..
                } = &e.kind
                {
                    referenced.insert(r.id);
                }
            })
        };
        match exe {
            Exe::Task(t) => {
                for d in t
                    .inputs
                    .iter()
                    .flatten()
                    .chain(&t.postinputs)
                    .chain(&t.outputs)
                {
                    d.expr.iter().for_each(&mut note);
                }
                for p in placeholders(&t.command.parts) {
                    note(&p.expr);
                }
                for (_, e) in &t.runtime {
                    note(e);
                }
            }
            Exe::Workflow(w) => {
                for d in w.inputs.iter().flatten().chain(w.outputs.iter().flatten()) {
                    d.expr.iter().for_each(&mut note);
                }
                visit_body(&w.body, &mut |n| match n {
                    WorkflowNode::Decl(d) => d.expr.iter().for_each(&mut note),
                    WorkflowNode::Call(c) => c.inputs.iter().for_each(|(_, e)| note(e)),
                    WorkflowNode::Scatter(s) => note(&s.expr),
                    WorkflowNode::Conditional(c) => note(&c.expr),
                });
            }
        }
        ExeCx { exe, referenced }
    }

    fn is_task(&self) -> bool {
        matches!(self.exe, Exe::Task(_))
    }

    /// Whether the task or workflow has an input section.
    fn has_input_section(&self) -> bool {
        match self.exe {
            Exe::Task(t) => t.inputs.is_some(),
            Exe::Workflow(w) => w.inputs.is_some(),
        }
    }
}

/// Where a declaration is in its task or workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// In the input section.
    Input,
    /// Elsewhere at the top level of the task or workflow body.
    Body,
    /// In a scatter or conditional section.
    Section,
    Output,
}

/// Call `f` on each workflow node, depth first.
fn visit_body<'a>(body: &'a [WorkflowNode], f: &mut dyn FnMut(&'a WorkflowNode)) {
    for n in body {
        f(n);
        match n {
            WorkflowNode::Scatter(s) => visit_body(&s.body, f),
            WorkflowNode::Conditional(c) => visit_body(&c.body, f),
            _ => {}
        }
    }
}

/// Call `f` on an expression and each expression within it, in miniwdl's order.
fn visit_exprs(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    for ch in children(e) {
        if let Child::Expr(ch) = ch {
            visit_exprs(ch, f);
        }
    }
}

/// A child of an expression.
enum Child<'a> {
    Expr(&'a Expr),
    Placeholder(&'a Placeholder),
}

/// The children of an expression in miniwdl's order: a string's placeholders, each
/// followed by its expression, or the expressions within others.
fn children(e: &Expr) -> Vec<Child<'_>> {
    let exprs: Vec<&Expr> = match &e.kind {
        ExprKind::String(s) => {
            return placeholders(&s.parts)
                .flat_map(|p| [Child::Placeholder(p), Child::Expr(&p.expr)])
                .collect();
        }
        ExprKind::Array(items) => items.iter().collect(),
        ExprKind::Pair(a, b) => vec![a, b],
        ExprKind::Map(entries) => entries.iter().flat_map(|(k, v)| [k, v]).collect(),
        ExprKind::Struct { members, .. } => members.iter().map(|(_, v)| v).collect(),
        ExprKind::IfThenElse(c, a, b) => vec![c, a, b],
        ExprKind::Apply { args, .. } => args.iter().collect(),
        ExprKind::Get { base, .. } => vec![base],
        ExprKind::Boolean(_)
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Null
        | ExprKind::Ident { .. } => vec![],
    };
    exprs.into_iter().map(Child::Expr).collect()
}

fn placeholders(parts: &[StringPart]) -> impl Iterator<Item = &Placeholder> {
    parts.iter().filter_map(|p| match p {
        StringPart::Placeholder(p) => Some(p),
        StringPart::Text(_) => None,
    })
}

/// miniwdl's `MarkImportsUsed` for one document: the imports it uses a struct type,
/// task or workflow from. Fails as miniwdl does (a `KeyError`) on a struct type
/// that isn't known by the name an imported struct refers to it by.
fn imports_used(doc: &Document) -> std::result::Result<HashSet<usize>, (Pos, String)> {
    let mut used = HashSet::new();
    let mark = |ty: &Type, pos: Pos, used: &mut HashSet<usize>| {
        mark_structs(doc, ty, used).map_err(|name| (pos, format!("KeyError: {}", py::repr(&name))))
    };
    for st in &doc.struct_typedefs {
        for (_, ty) in &st.def.members {
            mark(ty, st.pos, &mut used)?;
        }
    }
    for t in &doc.tasks {
        for d in t
            .inputs
            .iter()
            .flatten()
            .chain(&t.postinputs)
            .chain(&t.outputs)
        {
            mark(&d.ty, d.pos, &mut used)?;
        }
    }
    if let Some(w) = &doc.workflow {
        for d in w.inputs.iter().flatten().chain(w.outputs.iter().flatten()) {
            mark(&d.ty, d.pos, &mut used)?;
        }
        let mut result = Ok(());
        visit_body(&w.body, &mut |n| match n {
            WorkflowNode::Decl(d) if result.is_ok() => result = mark(&d.ty, d.pos, &mut used),
            WorkflowNode::Call(c) if c.callee_id.len() == 2 => {
                if let Some(i) = doc
                    .imports
                    .iter()
                    .position(|i| i.namespace == c.callee_id[0])
                {
                    used.insert(i);
                }
            }
            _ => {}
        });
        result?;
    }
    Ok(used)
}

/// miniwdl's `MarkImportsUsed._mark_structs`; fails with the name of an unknown
/// struct type.
fn mark_structs(
    doc: &Document,
    ty: &Type,
    used: &mut HashSet<usize>,
) -> std::result::Result<(), String> {
    if let Kind::Struct { name, .. } = &ty.kind {
        let st = doc
            .struct_typedefs
            .iter()
            .find(|st| &st.name == name)
            .ok_or_else(|| name.clone())?;
        if let Some(i) = st.import {
            used.insert(i);
        }
    }
    for p in ty.parameters() {
        mark_structs(doc, &p, used)?;
    }
    Ok(())
}

struct Linter {
    lints: HashMap<*const (), Vec<Lint>>,
    /// ShellCheck's findings on each task's command, when it's used.
    shellcheck: Option<HashMap<*const (), ShellChecked>>,
}

/// The node a warning belongs to.
type Owner = *const ();

impl Linter {
    fn add(&mut self, cx: &DocCx, owner: Owner, linter: &'static str, pos: Pos, message: String) {
        let suppressed = cx.suppressed(linter, pos);
        self.lints.entry(owner).or_default().push(Lint {
            pos,
            linter,
            message,
            suppressed,
        });
    }

    // ---- the linters that run together, visiting each node before its children
    // (miniwdl's `Walker.Multi`) ----

    fn document(&mut self, doc: &Document) -> Result<()> {
        let cx = DocCx::new(doc)?;
        let owner = key(doc);
        // NameCollision
        for imp in &doc.imports {
            for st in &doc.struct_typedefs {
                if st.name == imp.namespace {
                    let message = format!(
                        "imported document namespace '{}' collides with {}struct type",
                        imp.namespace,
                        imported(st.import)
                    );
                    self.add(&cx, owner, "NameCollision", imp.pos, message);
                }
            }
        }
        // UnusedImport
        for (i, imp) in doc.imports.iter().enumerate() {
            if !cx.imports_used.contains(&i) {
                let message = format!(
                    "no use of workflow, tasks, or structs defined in the imported document {}",
                    imp.namespace
                );
                self.add(&cx, owner, "UnusedImport", imp.pos, message);
            }
        }
        // ImportNewerWDL
        for imp in &doc.imports {
            if imp.doc.version > doc.version {
                let message = "imported document has newer WDL version".to_string();
                self.add(&cx, owner, "ImportNewerWDL", imp.pos, message);
            }
        }
        // (MissingVersion concerns draft-2 documents, which aren't supported.)

        for imp in &doc.imports {
            self.document(&imp.doc)?;
        }
        for t in &doc.tasks {
            self.task(&cx, t)?;
        }
        if let Some(w) = &doc.workflow {
            self.workflow(&cx, w)?;
        }
        Ok(())
    }

    fn task(&mut self, cx: &DocCx, t: &Task) -> Result<()> {
        let owner = key(t);
        let doc = cx.doc;
        // NameCollision
        for imp in &doc.imports {
            if imp.namespace == t.name {
                let message = format!(
                    "task name '{}' collides with imported document namespace",
                    t.name
                );
                self.add(cx, owner, "NameCollision", t.pos, message);
            }
        }
        for st in &doc.struct_typedefs {
            if st.name == t.name {
                let message = format!(
                    "task name '{}' colides with {}struct type",
                    t.name,
                    imported(st.import)
                );
                self.add(cx, owner, "NameCollision", t.pos, message);
            }
        }
        self.command_shellcheck(cx, t);
        self.mixed_indentation(cx, t);
        // UnknownRuntimeKey
        let v1_2 = cx.version() >= Version::V1_2;
        for (k, e) in &t.runtime {
            let known = KNOWN_RUNTIME_KEYS.contains(&k.as_str())
                || (v1_2 && matches!(k.as_str(), "return_codes" | "max_retries"));
            if !known {
                let message = format!("unknown entry in task runtime section: {k}");
                self.add(cx, owner, "UnknownRuntimeKey", e.pos, message);
            }
        }
        self.unexpected_runtime_value(cx, t);
        // Deprecated
        if v1_2 {
            if let Some(section) = t.runtime_section.as_ref().filter(|s| !s.requirements) {
                let message = "use task requirements/hints sections instead of runtime section \
                               [WDL >= 1.2]";
                self.add(cx, owner, "Deprecated", section.pos, message.to_string());
            }
            for (key, instead) in [("docker", "container"), ("returnCodes", "return_codes")] {
                if let Some((_, e)) = t.runtime.iter().find(|(k, _)| k == key) {
                    let message = format!(
                        "use {instead} instead of {key} runtime/requirements attribute [WDL >= 1.2]"
                    );
                    self.add(cx, owner, "Deprecated", e.pos, message);
                }
            }
        }

        let ex = ExeCx::new(Exe::Task(t));
        for d in t.inputs.iter().flatten() {
            self.decl(cx, &ex, d, Role::Input)?;
        }
        for d in &t.postinputs {
            self.decl(cx, &ex, d, Role::Body)?;
        }
        self.command(cx, &ex, &t.command, owner)?;
        for d in &t.outputs {
            self.decl(cx, &ex, d, Role::Output)?;
        }
        for (_, e) in &t.runtime {
            self.expr(cx, &ex, e, owner)?;
        }
        Ok(())
    }

    fn command(&mut self, cx: &DocCx, ex: &ExeCx, command: &Command, owner: Owner) -> Result<()> {
        for p in placeholders(&command.parts) {
            self.placeholder(cx, p, owner);
            self.expr(cx, ex, &p.expr, owner)?;
        }
        Ok(())
    }

    fn workflow(&mut self, cx: &DocCx, w: &Workflow) -> Result<()> {
        let owner = key(w);
        let doc = cx.doc;
        // NameCollision
        for imp in &doc.imports {
            if imp.namespace == w.name {
                let message = format!(
                    "workflow name '{}' collides with imported document namespace",
                    w.name
                );
                self.add(cx, owner, "NameCollision", w.pos, message);
            }
        }
        for st in &doc.struct_typedefs {
            if st.name == w.name {
                let message = format!(
                    "workflow name '{}' colides with {}struct type",
                    w.name,
                    imported(st.import)
                );
                self.add(cx, owner, "NameCollision", w.pos, message);
            }
        }

        let ex = ExeCx::new(Exe::Workflow(w));
        for d in w.inputs.iter().flatten() {
            self.decl(cx, &ex, d, Role::Input)?;
        }
        self.body(cx, &ex, &w.body, Role::Body)?;
        for d in w.outputs.iter().flatten() {
            self.decl(cx, &ex, d, Role::Output)?;
        }
        Ok(())
    }

    fn body(&mut self, cx: &DocCx, ex: &ExeCx, body: &[WorkflowNode], role: Role) -> Result<()> {
        for n in body {
            match n {
                WorkflowNode::Decl(d) => self.decl(cx, ex, d, role)?,
                WorkflowNode::Call(c) => self.call(cx, ex, c)?,
                WorkflowNode::Scatter(s) => self.scatter(cx, ex, s)?,
                WorkflowNode::Conditional(c) => self.conditional(cx, ex, c)?,
            }
        }
        Ok(())
    }

    fn scatter(&mut self, cx: &DocCx, ex: &ExeCx, s: &Scatter) -> Result<()> {
        let owner = key(s);
        let doc = cx.doc;
        // NameCollision
        let v = &s.variable;
        for imp in &doc.imports {
            if &imp.namespace == v {
                let message =
                    format!("scatter variable '{v}' collides with imported document namespace");
                self.add(cx, owner, "NameCollision", s.pos, message);
            }
        }
        if doc.workflow.as_ref().is_some_and(|w| &w.name == v) {
            let message = format!("scatter variable '{v}' collides with workflow name");
            self.add(cx, owner, "NameCollision", s.pos, message);
        }
        for t in &doc.tasks {
            if &t.name == v {
                let message = format!("scatter variable '{v}' collides with a task name");
                self.add(cx, owner, "NameCollision", s.pos, message);
            }
        }
        for st in &doc.struct_typedefs {
            if &st.name == v {
                let message = format!(
                    "scatter variable '{v}' colides with {}struct type",
                    imported(st.import)
                );
                self.add(cx, owner, "NameCollision", s.pos, message);
            }
        }
        self.expr(cx, ex, &s.expr, owner)?;
        self.body(cx, ex, &s.body, Role::Section)
    }

    fn conditional(&mut self, cx: &DocCx, ex: &ExeCx, c: &Conditional) -> Result<()> {
        self.expr(cx, ex, &c.expr, key(c))?;
        self.body(cx, ex, &c.body, Role::Section)
    }

    fn decl(&mut self, cx: &DocCx, ex: &ExeCx, d: &Decl, role: Role) -> Result<()> {
        let owner = key(d);
        let doc = cx.doc;
        let fail = |name: String| cx.failure(d.pos, format!("KeyError: {}", py::repr(&name)));
        let add_typed = |this: &mut Self, linter: &'static str, e: &Expr| {
            let message = format!("{} {} = :{}:", d.ty, d.name, e.ty);
            this.add(cx, owner, linter, d.pos, message);
        };
        if let Some(e) = &d.expr {
            // StringCoercion
            let in_task = ex.is_task();
            if compound_coercion(&d.ty, &e.ty, is_string, &|t| !stringy(t, in_task))
                .map_err(fail)?
            {
                add_typed(self, "StringCoercion", e);
            }
            // ArrayCoercion
            if is_array_coercion(&d.ty, &e.ty) {
                add_typed(self, "ArrayCoercion", e);
            }
            // UnverifiedStruct
            if compound_coercion(&d.ty, &e.ty, is_struct, &unverified_struct).map_err(fail)? {
                let message = format!(
                    "{} {} = :{}: -- struct initializer isn't statically verified",
                    d.ty, d.name, e.ty
                );
                self.add(cx, owner, "UnverifiedStruct", d.pos, message);
            }
        }
        // NonStringKeyMapJSON
        let section = match role {
            Role::Input => Some("input"),
            Role::Output => Some("output"),
            _ => None,
        };
        if let Some(section) = section
            && let Some(bad) = map_with_non_string_key(&d.ty)
        {
            let message = format!(
                "{section} {} {} contains {bad}; {NON_STRING_KEY_MAP}",
                d.ty, d.name
            );
            self.add(cx, owner, "NonStringKeyMapJSON", d.pos, message);
        }
        if let Some(e) = &d.expr {
            // OptionalCoercion
            if !e.ty.coerces(&d.ty, true) && !is_array_coercion(&d.ty, &e.ty) {
                add_typed(self, "OptionalCoercion", e);
            }
            // NonemptyCoercion, except for heuristic exceptions like
            // `Array[File]+ outp = glob(...)`
            let reads = matches!(&e.kind, ExprKind::Apply { function, .. }
                if matches!(function.as_str(), "glob" | "read_lines" | "read_tsv" | "read_array"));
            if is_nonempty_coercion(&d.ty, &e.ty) && !reads {
                add_typed(self, "NonemptyCoercion", e);
            }
        }
        // NameCollision
        let name = &d.name;
        for imp in &doc.imports {
            if &imp.namespace == name {
                let message =
                    format!("declaration of '{name}' collides with imported document namespace");
                self.add(cx, owner, "NameCollision", d.pos, message);
            }
        }
        if doc.workflow.as_ref().is_some_and(|w| &w.name == name) {
            let message = format!("declaration of '{name}' collides with workflow name");
            self.add(cx, owner, "NameCollision", d.pos, message);
        }
        for t in &doc.tasks {
            if &t.name == name {
                let message = format!("declaration of '{name}' collides with a task name");
                self.add(cx, owner, "NameCollision", d.pos, message);
            }
        }
        for st in &doc.struct_typedefs {
            if &st.name == name {
                let message = format!(
                    "declaration of '{name}' colides with {}struct type",
                    imported(st.import)
                );
                self.add(cx, owner, "NameCollision", d.pos, message);
            }
        }
        // UnusedDeclaration
        if role != Role::Output && !ex.referenced.contains(&d.id) && !unused_ok(ex, d) {
            let message = format!("nothing references {} {}", d.ty, d.name);
            self.add(cx, owner, "UnusedDeclaration", d.pos, message);
        }
        // UnnecessaryQuantifier
        if let Some(e) = &d.expr {
            let task_output_file = ex.is_task()
                && role == Role::Output
                && matches!(d.ty.kind, Kind::File | Kind::Directory);
            if d.ty.optional && !e.ty.optional && !task_output_file {
                let message = if !ex.has_input_section() || role == Role::Input {
                    format!(
                        "input {} {} is implicitly optional since it has a default; consider \
                         removing ? quantifier, which may not behave consistently between WDL \
                         interpreters",
                        d.ty, d.name
                    )
                } else {
                    format!(
                        "unnecessary optional quantifier (?) for non-input {} {}",
                        d.ty, d.name
                    )
                };
                self.add(cx, owner, "UnnecessaryQuantifier", d.pos, message);
            }
        }
        // UnboundDeclaration
        if d.expr.is_none() && role != Role::Input {
            let message = format!(
                "{} {} should either be in the input section or bound to an expression",
                d.ty, d.name
            );
            self.add(cx, owner, "UnboundDeclaration", d.pos, message);
        }

        if let Some(e) = &d.expr {
            self.expr(cx, ex, e, owner)?;
        }
        Ok(())
    }

    fn call(&mut self, cx: &DocCx, ex: &ExeCx, c: &Call) -> Result<()> {
        let owner = key(c);
        let doc = cx.doc;
        let fail = |name: String| cx.failure(c.pos, format!("KeyError: {}", py::repr(&name)));
        let iface = c.callee.interface();
        let inputs: Vec<(&str, &Expr, &crate::typed::InputDecl)> = c
            .inputs
            .iter()
            .map(|(name, e)| (name.as_str(), e, iface.input(name).expect("call input")))
            .collect();
        let input_message = |name: &str, decl: &crate::typed::InputDecl, e: &Expr| {
            format!("input {} {name} = :{}:", decl.ty, e.ty)
        };
        // StringCoercion
        for &(name, e, decl) in &inputs {
            if compound_coercion(&decl.ty, &e.ty, is_string, &|t| {
                !matches!(t.kind, Kind::String | Kind::Any)
            })
            .map_err(fail)?
            {
                self.add(
                    cx,
                    owner,
                    "StringCoercion",
                    e.pos,
                    input_message(name, decl, e),
                );
            }
        }
        // ArrayCoercion
        for &(name, e, decl) in &inputs {
            if is_array_coercion(&decl.ty, &e.ty) {
                let message = input_message(name, decl, e);
                self.add(cx, owner, "ArrayCoercion", e.pos, message);
            }
        }
        // UnverifiedStruct
        for &(name, e, decl) in &inputs {
            if compound_coercion(&decl.ty, &e.ty, is_struct, &unverified_struct).map_err(fail)? {
                let message = format!(
                    "input {} {name} = :{}: -- struct initializer isn't statically verified",
                    decl.ty, e.ty
                );
                self.add(cx, owner, "UnverifiedStruct", e.pos, message);
            }
        }
        // NonStringKeyMapJSON
        for &(name, e, decl) in &inputs {
            if let Some(bad) = map_with_non_string_key(&decl.ty) {
                let message = format!(
                    "input {} {name} contains {bad}; {NON_STRING_KEY_MAP}",
                    decl.ty
                );
                self.add(cx, owner, "NonStringKeyMapJSON", e.pos, message);
            }
        }
        // OptionalCoercion (an input with a default may be given an optional value)
        for &(name, e, decl) in &inputs {
            let ty = decl
                .ty
                .with_optional(decl.ty.optional || decl.default.is_some());
            if !e.ty.coerces(&ty, true) && !is_array_coercion(&ty, &e.ty) {
                let message = input_message(name, decl, e);
                self.add(cx, owner, "OptionalCoercion", e.pos, message);
            }
        }
        // NonemptyCoercion
        for &(name, e, decl) in &inputs {
            if is_nonempty_coercion(&decl.ty, &e.ty) {
                let message = input_message(name, decl, e);
                self.add(cx, owner, "NonemptyCoercion", e.pos, message);
            }
        }
        // IncompleteCall: the names of the required inputs not supplied (miniwdl
        // lists them in set order, which varies from run to run; we keep the callee's)
        let mut missing: Vec<&str> = Vec::new();
        for (name, _) in &iface.required_inputs {
            let name = name.rsplit('.').next().unwrap_or(name);
            if !missing.contains(&name) {
                missing.push(name);
            }
        }
        missing.retain(|name| !c.inputs.iter().any(|(n, _)| n == name));
        if !missing.is_empty() {
            let message = format!(
                "required input(s) omitted in call to {} ({})",
                c.callee.name(),
                missing.join(", ")
            );
            self.add(cx, owner, "IncompleteCall", c.pos, message);
        }
        // NameCollision
        for imp in &doc.imports {
            if imp.namespace == c.name {
                let message = format!(
                    "call name '{}' collides with imported document namespace",
                    c.name
                );
                self.add(cx, owner, "NameCollision", c.pos, message);
            }
        }
        for st in &doc.struct_typedefs {
            if st.name == c.name {
                let message = format!(
                    "call name '{}' collides with {}struct type",
                    c.name,
                    imported(st.import)
                );
                self.add(cx, owner, "NameCollision", c.pos, message);
            }
        }
        // UnusedCall
        if let Exe::Workflow(w) = ex.exe
            && !iface.outputs.is_empty()
            && !ex.referenced.contains(&c.id)
            && w.outputs.is_some()
        {
            let message = format!(
                "nothing references the outputs of the call {} nor are are they output from \
                     the workflow {}",
                c.name, w.name
            );
            self.add(cx, owner, "UnusedCall", c.pos, message);
        }

        for (_, e) in &c.inputs {
            self.expr(cx, ex, e, owner)?;
        }
        Ok(())
    }

    fn placeholder(&mut self, cx: &DocCx, p: &Placeholder, owner: Owner) {
        // Deprecated
        if !p.options.is_empty() && cx.version() >= Version::V1_1 {
            let message = "use sep()/select_first()/if-then-else expressions instead of \
                           sep/default/true/false placeholder options [WDL >= 1.1]"
                .to_string();
            self.add(cx, owner, "Deprecated", p.pos, message);
        }
    }

    fn expr(&mut self, cx: &DocCx, ex: &ExeCx, e: &Expr, owner: Owner) -> Result<()> {
        let fail = |name: String| cx.failure(e.pos, format!("KeyError: {}", py::repr(&name)));
        let static_args = match &e.kind {
            ExprKind::Apply { function, args } => {
                stdlib::static_arguments(function, cx.version()).map(|sig| (function, args, sig))
            }
            _ => None,
        };
        let arg_message = |sig: &Type, function: &str, arg: &Expr| {
            format!("{sig} argument of {function}() = :{}:", arg.ty)
        };

        // StringCoercion
        match &e.kind {
            ExprKind::Apply { function, args }
                if function == "_add" || function == "_interpolation_add" =>
            {
                let mut any_string = false;
                let mut any_string_literal = false;
                let mut non_string = None;
                for arg in args {
                    if is_string(&arg.ty) {
                        any_string = true;
                        if matches!(arg.kind, ExprKind::String(_)) {
                            any_string_literal = true;
                        }
                    } else if !matches!(arg.ty.kind, Kind::File | Kind::Directory) {
                        non_string = Some(&arg.ty);
                    }
                }
                if let (true, Some(ns)) = (any_string, non_string) {
                    if cx.version() >= Version::V1_1 {
                        let message = format!(
                            "use interpolation instead of concatenating :String: + :{ns}: \
                             [deprecated in WDL >=1.1]"
                        );
                        self.add(cx, owner, "StringCoercion", e.pos, message);
                    } else if !any_string_literal && function != "_interpolation_add" {
                        let message = format!(
                            "consider interpolation instead of concatenating :String: + :{ns}:"
                        );
                        self.add(cx, owner, "StringCoercion", e.pos, message);
                    }
                }
            }
            ExprKind::Array(items) => {
                let mut any_string = false;
                let mut all_string = true;
                let mut item_types = Vec::new();
                for item in items {
                    if is_string(&item.ty) {
                        any_string = true;
                    } else if !matches!(item.ty.kind, Kind::File | Kind::Directory | Kind::Any) {
                        all_string = false;
                    }
                    item_types.push(format!(":{}:", item.ty));
                }
                if any_string && !all_string {
                    let message = format!("{} literal = [{}]", e.ty, item_types.join(", "));
                    self.add(cx, owner, "StringCoercion", e.pos, message);
                }
            }
            _ => {}
        }
        if let Some((function, args, sig)) = &static_args
            && !matches!(function.as_str(), "basename" | "write_lines" | "write_tsv")
        {
            let in_task = ex.is_task();
            for (f_i, arg) in sig.iter().zip(args.iter()) {
                if compound_coercion(f_i, &arg.ty, is_string, &|t| !stringy(t, in_task))
                    .map_err(fail)?
                {
                    let message = arg_message(f_i, function, arg);
                    self.add(cx, owner, "StringCoercion", arg.pos, message);
                }
            }
        }
        // ArrayCoercion
        if let Some((function, args, sig)) = &static_args {
            for (f_i, arg) in sig.iter().zip(args.iter()) {
                if is_array_coercion(f_i, &arg.ty) {
                    let message = arg_message(f_i, function, arg);
                    self.add(cx, owner, "ArrayCoercion", arg.pos, message);
                }
            }
        }
        // NonStringKeyMapJSON
        if let ExprKind::Apply { function, args } = &e.kind
            && function == "write_json"
            && !args.is_empty()
            && let Some(bad) = map_with_non_string_key(&args[0].ty)
        {
            let message = format!("write_json() argument contains {bad}; {NON_STRING_KEY_MAP}");
            self.add(cx, owner, "NonStringKeyMapJSON", args[0].pos, message);
        }
        // OptionalCoercion
        if let ExprKind::Apply { function, args } = &e.kind {
            if matches!(
                function.as_str(),
                "_add" | "_sub" | "_mul" | "_div" | "_land" | "_lor"
            ) {
                let (a, b) = (&args[0].ty, &args[1].ty);
                if a.optional || b.optional {
                    let message = format!("infix operator has :{a}: and :{b}: operands");
                    self.add(cx, owner, "OptionalCoercion", e.pos, message);
                }
            } else if let Some((function, args, sig)) = &static_args {
                for (f_i, arg) in sig.iter().zip(args.iter()) {
                    if !arg.ty.coerces(f_i, true) && !is_array_coercion(f_i, &arg.ty) {
                        let message = arg_message(f_i, function, arg);
                        self.add(cx, owner, "OptionalCoercion", arg.pos, message);
                    }
                }
            }
        }
        // NonemptyCoercion
        if let Some((function, args, sig)) = &static_args {
            for (f_i, arg) in sig.iter().zip(args.iter()) {
                if is_nonempty_coercion(f_i, &arg.ty) {
                    let message = arg_message(f_i, function, arg);
                    self.add(cx, owner, "NonemptyCoercion", arg.pos, message);
                }
            }
        }
        // ForwardReference
        if let ExprKind::Ident {
            name,
            referee: Some(r),
        } = &e.kind
        {
            let (rp, p) = (r.pos, e.pos);
            if rp.line > p.line || (rp.line == p.line && rp.column > p.column) {
                let message = match r.call {
                    false => format!("reference to {name} precedes its declaration"),
                    true => format!("reference to output {name} precedes the call"),
                };
                self.add(cx, owner, "ForwardReference", e.pos, message);
            }
        }
        // SelectArray
        if let ExprKind::Apply { function, args } = &e.kind
            && (function == "select_first" || function == "select_all")
            && let Some(item) = args[0].ty.item()
            && !item.optional
        {
            let message = format!("array of non-optional items passed to {function}");
            self.add(cx, owner, "SelectArray", args[0].pos, message);
        }
        // Deprecated
        if let ExprKind::Struct {
            type_name: None, ..
        } = &e.kind
            && cx.version() >= Version::V1_1
        {
            let message = "replace 'object' with specific struct type [WDL >= 1.1]".to_string();
            self.add(cx, owner, "Deprecated", e.pos, message);
        }

        for ch in children(e) {
            match ch {
                Child::Expr(ch) => self.expr(cx, ex, ch, owner)?,
                Child::Placeholder(p) => self.placeholder(cx, p, owner),
            }
        }
        Ok(())
    }

    fn command_shellcheck(&mut self, cx: &DocCx, t: &Task) {
        let owner = key(t);
        let Some(checked) = self.shellcheck.as_mut().and_then(|sc| sc.remove(&owner)) else {
            return;
        };
        let col_offset = checked.col_offset;
        let pos = t.command.pos;
        let items = match checked.output {
            Some(items) => items,
            None => {
                let message = "shellcheck failed on the task command; update shellcheck \
                               version or use --no-shellcheck to suppress this warning"
                    .to_string();
                self.add(cx, owner, "CommandShellCheck", pos, message);
                return;
            }
        };
        if items.is_empty() {
            return;
        }
        let parse_failed = |this: &mut Self| {
            let message = "error parsing shellcheck output JSON; update shellcheck version or \
                           use --no-shellcheck to suppress this warning"
                .to_string();
            this.add(cx, owner, "CommandShellCheck", pos, message);
        };
        let Ok(serde_json::Value::Array(items)) = serde_json::from_slice(&items) else {
            return parse_failed(self);
        };
        for item in items {
            let fields = (
                item.get("code").and_then(|c| c.as_i64()),
                item.get("message").and_then(|m| m.as_str()),
                item.get("line").and_then(|l| l.as_i64()),
                item.get("column").and_then(|c| c.as_i64()),
            );
            let (Some(code), Some(message), Some(line), Some(column)) = fields else {
                return parse_failed(self);
            };
            // SC2154 "var is referenced but not assigned" doesn't apply to `env`
            // declarations, which the command gets in its environment
            let var = message.split(' ').next().unwrap_or_default();
            let env = t.inputs.iter().flatten().chain(&t.postinputs);
            if code == 2154 && env.filter(|d| d.env).any(|d| d.name == var) {
                continue;
            }
            let line = (pos.line as i64 + line - 1).max(0) as u32;
            let column = (col_offset as i64 + column - 1).max(0) as u32;
            let at = Pos {
                line,
                column,
                end_line: line,
                end_column: column,
            };
            self.add(
                cx,
                owner,
                "CommandShellCheck",
                at,
                format!("SC{code} {message}"),
            );
        }
    }

    fn mixed_indentation(&mut self, cx: &DocCx, t: &Task) {
        let mut command = String::new();
        for part in &t.command.parts {
            match part {
                StringPart::Text(text) => command.push_str(text),
                StringPart::Placeholder(_) => command.push('$'),
            }
        }
        for (ofs, line) in command.split('\n').enumerate() {
            let indentation: String = line.chars().take_while(|&c| py::is_space(c)).collect();
            if indentation.contains(' ') && indentation.contains('\t') {
                let line_no = t.command.pos.line + ofs as u32;
                let pos = Pos {
                    line: line_no,
                    column: 1,
                    end_line: line_no,
                    end_column: line.chars().count() as u32,
                };
                let message = "command indented with both spaces & tabs".to_string();
                self.add(cx, key(t), "MixedIndentation", pos, message);
                break;
            }
        }
    }

    fn unexpected_runtime_value(&mut self, cx: &DocCx, t: &Task) {
        let owner = key(t);
        for (k, e) in &t.runtime {
            let expected: &[&str] = match k.as_str() {
                "cpu" => &["Int", "Float", "String"],
                "memory" => &["Int", "String"],
                "docker" => &["String", "Array"],
                "gpu" => &["Boolean"],
                _ => continue,
            };
            let class = match e.ty.kind {
                Kind::Int => "Int",
                Kind::Float => "Float",
                Kind::String => "String",
                Kind::Array { .. } => "Array",
                Kind::Boolean => "Boolean",
                _ => "",
            };
            if !expected.contains(&class) {
                let message = format!("expected {} for task runtime.{k}", expected.join("/"));
                self.add(cx, owner, "UnexpectedRuntimeValue", e.pos, message);
            }
        }
        let runtime = |k: &str| t.runtime.iter().find(|(n, _)| n == k).map(|(_, e)| e);
        // a String cpu is expected to be an integer literal or a single placeholder
        // for an Int
        if let Some(cpu) = runtime("cpu").filter(|e| is_string(&e.ty)) {
            let ok = match &cpu.kind {
                ExprKind::String(s) if s.parts.len() == 1 => match &s.parts[0] {
                    StringPart::Text(text) => !text.is_empty() && text.chars().all(py::is_digit),
                    StringPart::Placeholder(p) => matches!(p.expr.ty.kind, Kind::Int),
                },
                _ => false,
            };
            if !ok {
                let message = "expected Int for task runtime.cpu".to_string();
                self.add(cx, owner, "UnexpectedRuntimeValue", cpu.pos, message);
            }
        }
        if let Some(memory) = runtime("memory")
            && let ExprKind::String(s) = &memory.kind
            && let [StringPart::Text(text)] = s.parts.as_slice()
            && parse_byte_size(text).is_none()
        {
            let message = "runtime.memory doesn't follow expected format like '8G' \
                                       or '1024 MiB'"
                .to_string();
            self.add(cx, owner, "UnexpectedRuntimeValue", memory.pos, message);
        }
    }

    // ---- FileCoercion, which runs by itself afterwards, visiting children first
    // (and not task outputs) ----

    fn file_coercion_document(&mut self, doc: &Document) -> Result<()> {
        let cx = DocCx::new(doc)?;
        for imp in &doc.imports {
            self.file_coercion_document(&imp.doc)?;
        }
        for t in &doc.tasks {
            let owner = key(&**t);
            for d in t.inputs.iter().flatten().chain(&t.postinputs) {
                self.file_coercion_decl(&cx, d)?;
            }
            for p in placeholders(&t.command.parts) {
                self.file_coercion_expr(&cx, &p.expr, owner)?;
            }
            for (_, e) in &t.runtime {
                self.file_coercion_expr(&cx, e, owner)?;
            }
        }
        if let Some(w) = &doc.workflow {
            for d in w.inputs.iter().flatten() {
                self.file_coercion_decl(&cx, d)?;
            }
            self.file_coercion_body(&cx, &w.body)?;
            for d in w.outputs.iter().flatten() {
                self.file_coercion_decl(&cx, d)?;
            }
        }
        Ok(())
    }

    fn file_coercion_body(&mut self, cx: &DocCx, body: &[WorkflowNode]) -> Result<()> {
        for n in body {
            match n {
                WorkflowNode::Decl(d) => self.file_coercion_decl(cx, d)?,
                WorkflowNode::Call(c) => {
                    let owner = key(c);
                    for (_, e) in &c.inputs {
                        self.file_coercion_expr(cx, e, owner)?;
                    }
                    let iface = c.callee.interface();
                    for (name, e) in &c.inputs {
                        let decl = iface.input(name).expect("call input");
                        let coerced = compound_coercion(&decl.ty, &e.ty, is_file, &not_file)
                            .map_err(|n| {
                                cx.failure(c.pos, format!("KeyError: {}", py::repr(&n)))
                            })?;
                        if coerced {
                            let message = format!("input {} {name} = :{}:", decl.ty, e.ty);
                            self.add(cx, owner, "FileCoercion", e.pos, message);
                        }
                    }
                }
                WorkflowNode::Scatter(s) => {
                    self.file_coercion_expr(cx, &s.expr, key(s))?;
                    self.file_coercion_body(cx, &s.body)?;
                }
                WorkflowNode::Conditional(c) => {
                    self.file_coercion_expr(cx, &c.expr, key(c))?;
                    self.file_coercion_body(cx, &c.body)?;
                }
            }
        }
        Ok(())
    }

    fn file_coercion_decl(&mut self, cx: &DocCx, d: &Decl) -> Result<()> {
        let owner = key(d);
        let Some(e) = &d.expr else {
            return Ok(());
        };
        self.file_coercion_expr(cx, e, owner)?;
        let coerced = compound_coercion(&d.ty, &e.ty, is_file, &not_file)
            .map_err(|n| cx.failure(d.pos, format!("KeyError: {}", py::repr(&n))))?;
        // WDL 1.2 allows File and Directory declarations relative to the WDL
        // source, so these are only reported where the path looks wrong
        let v1_2 = cx.version() >= Version::V1_2;
        let suspicious = || suspicious_path(&d.ty, e, &cx.source_dir());
        let message = format!("{} {} = :{}:", d.ty, d.name, e.ty);
        if coerced {
            // a URI is probably meant as a default input
            let uri = match &e.kind {
                ExprKind::String(s) => string_literal(s).is_some_and(|t| t.contains("://")),
                _ => false,
            };
            if uri {
                let message = format!(
                    "{} {} = \"URI\" may work with miniwdl, but for WDL portability, provide \
                     default URI in inputs JSON file",
                    d.ty, d.name
                );
                self.add(cx, owner, "FileCoercion", d.pos, message);
            } else if !v1_2 || suspicious() {
                self.add(cx, owner, "FileCoercion", d.pos, message);
            }
        } else if v1_2 && suspicious() {
            self.add(cx, owner, "FileCoercion", d.pos, message);
        }
        Ok(())
    }

    fn file_coercion_expr(&mut self, cx: &DocCx, e: &Expr, owner: Owner) -> Result<()> {
        for ch in children(e) {
            if let Child::Expr(ch) = ch {
                self.file_coercion_expr(cx, ch, owner)?;
            }
        }
        let ExprKind::Apply { function, args } = &e.kind else {
            return Ok(());
        };
        if let Some(sig) = stdlib::static_arguments(function, cx.version()) {
            for (f_i, arg) in sig.iter().zip(args) {
                let coerced = compound_coercion(f_i, &arg.ty, is_file, &not_file)
                    .map_err(|n| cx.failure(e.pos, format!("KeyError: {}", py::repr(&n))))?;
                if coerced {
                    let message = format!("{f_i} argument of {function}() = :{}:", arg.ty);
                    self.add(cx, owner, "FileCoercion", arg.pos, message);
                }
            }
        } else if function == "size" {
            let ty = &args[0].ty;
            let file = |t: &Type| matches!(t.kind, Kind::File);
            if !file(ty) && !ty.item().is_some_and(file) {
                let message = format!("File?/Array[File?] argument of size() = :{ty}:");
                self.add(cx, owner, "FileCoercion", args[0].pos, message);
            }
        }
        Ok(())
    }
}

const NON_STRING_KEY_MAP: &str =
    "Maps with non-String keys are not JSON-serializable per WDL spec (miniwdl may allow)";

const KNOWN_RUNTIME_KEYS: &[&str] = &[
    "awsBatchRetryAttempts",
    "bootDiskSizeGb",
    "container",
    "continueOnReturnCode",
    "cpu",
    "cpuPlatform",
    "disk",
    "disks",
    "docker",
    "dockerWorkingDir",
    "dx_instance_type",
    "gpu",
    "gpuCount",
    "gpuType",
    "inlineDockerfile",
    "maxRetries",
    "memory",
    "noAddress",
    "preemptible",
    "queueArn",
    "returnCodes",
    "time",
    "zones",
];

/// What a string literal used as a File or Directory relative to the WDL source
/// refers to (miniwdl's `_SourceRelativePathKind`).
#[derive(PartialEq)]
enum PathKind {
    /// The document isn't a local file.
    Unavailable,
    Absolute,
    /// Outside the document's directory.
    Escapes,
    Missing,
    Ok,
    WrongKind,
}

/// miniwdl's `_file_coercion_literal_status`, for an expression coerced to a
/// File or Directory: `None` unless it's a string literal.
fn path_literal_kind(to: &Type, e: &Expr, source_dir: &str) -> Option<PathKind> {
    if !matches!(to.kind, Kind::File | Kind::Directory) {
        return None;
    }
    if matches!(e.ty.kind, Kind::Any | Kind::File | Kind::Directory) {
        return None;
    }
    if !e.ty.is_string() {
        return Some(PathKind::WrongKind);
    }
    let ExprKind::String(lit) = &e.kind else {
        return None;
    };
    let path = string_literal(lit)?;
    if path.contains("://") || path.starts_with('/') {
        return Some(PathKind::Absolute);
    }
    if source_dir.is_empty() {
        return Some(PathKind::Unavailable);
    }
    let directory = matches!(to.kind, Kind::Directory);
    let expected = if directory {
        path.trim_end_matches('/')
    } else {
        &path
    };
    let target = py::realpath(&py::join(source_dir, expected));
    if !py::path_really_within(&target.to_string_lossy(), source_dir) {
        return Some(PathKind::Escapes);
    }
    let Ok(meta) = std::fs::metadata(&target) else {
        return Some(PathKind::Missing);
    };
    Some(match directory {
        true if meta.is_dir() => PathKind::Ok,
        false if meta.is_file() => PathKind::Ok,
        _ => PathKind::WrongKind,
    })
}

/// Whether a WDL 1.2 declaration's File or Directory paths (looking into compound
/// literals) are unlikely to be valid paths relative to the WDL source (miniwdl's
/// `_file_coercion_decl_suspicious`).
fn suspicious_path(to: &Type, e: &Expr, source_dir: &str) -> bool {
    if let Some(kind) = path_literal_kind(to, e, source_dir) {
        return matches!(
            kind,
            PathKind::Absolute | PathKind::Escapes | PathKind::WrongKind
        ) || (kind == PathKind::Missing && !to.optional);
    }
    let pairs: Vec<(&Type, &Expr)> = match (&to.kind, &e.kind) {
        (Kind::Array { item, .. }, ExprKind::Array(items)) => {
            items.iter().map(|i| (&**item, i)).collect()
        }
        (Kind::Map { key, value, .. }, ExprKind::Map(entries)) => entries
            .iter()
            .flat_map(|(k, v)| [(&**key, k), (&**value, v)])
            .collect(),
        (Kind::Pair { left, right }, ExprKind::Pair(l, r)) => vec![(left, l), (right, r)]
            .into_iter()
            .map(|(t, e)| (&**t, &**e))
            .collect(),
        (Kind::Struct { def, .. }, ExprKind::Struct { members, .. }) => members
            .iter()
            .filter_map(|(name, m)| def.member(name).map(|t| (t, m)))
            .collect(),
        _ => vec![],
    };
    pairs
        .into_iter()
        .any(|(t, e)| suspicious_path(t, e, source_dir))
}

fn imported(import: Option<usize>) -> &'static str {
    match import {
        Some(_) => "imported ",
        None => "",
    }
}

fn is_string(t: &Type) -> bool {
    matches!(t.kind, Kind::String)
}

fn is_struct(t: &Type) -> bool {
    matches!(t.kind, Kind::Struct { .. })
}

fn is_file(t: &Type) -> bool {
    matches!(t.kind, Kind::File | Kind::Directory)
}

/// Types StringCoercion doesn't flag being used as a String: in a task, files too.
fn stringy(t: &Type, in_task: bool) -> bool {
    match t.kind {
        Kind::Any | Kind::String => true,
        Kind::File | Kind::Directory => in_task,
        _ => false,
    }
}

/// Types FileCoercion flags being used as a File.
fn not_file(t: &Type) -> bool {
    !matches!(t.kind, Kind::File | Kind::Directory | Kind::Any)
}

/// Types UnverifiedStruct flags being used as a struct.
fn unverified_struct(t: &Type) -> bool {
    matches!(
        t.kind,
        Kind::Any
            | Kind::Map {
                literal_keys: None,
                ..
            }
    )
}

/// miniwdl's `_compound_coercion`: whether using a value of type `from` as a `to`
/// coerces something of a type `pred` accepts to a type `base` accepts, looking
/// inside arrays, maps, pairs and structs. Fails with the name of a member of an
/// object that the struct lacks (a `KeyError` in miniwdl), unless it finds the
/// coercion first.
fn compound_coercion(
    to: &Type,
    from: &Type,
    base: fn(&Type) -> bool,
    pred: &dyn Fn(&Type) -> bool,
) -> std::result::Result<bool, String> {
    let cc = |to, from| compound_coercion(to, from, base, pred);
    match (&to.kind, &from.kind) {
        (Kind::Array { item: a, .. }, Kind::Array { item: b, .. }) => cc(a, b),
        (
            Kind::Map {
                key: ka, value: va, ..
            },
            Kind::Map {
                key: kb, value: vb, ..
            },
        ) => Ok(cc(ka, kb)? || cc(va, vb)?),
        (
            Kind::Pair {
                left: la,
                right: ra,
            },
            Kind::Pair {
                left: lb,
                right: rb,
            },
        ) => Ok(cc(la, lb)? || cc(ra, rb)?),
        (Kind::Struct { def, .. }, Kind::Struct { .. } | Kind::Object { .. })
            if !def.members.is_empty() && !from.parameters().is_empty() =>
        {
            let from_members = match &from.kind {
                Kind::Struct { def, .. } => def.members.clone(),
                Kind::Object { members } => members.get().clone(),
                _ => unreachable!(),
            };
            for (field, from_ty) in &from_members {
                let to_ty = def.member(field).ok_or_else(|| field.clone())?;
                if cc(to_ty, from_ty)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(base(to) && pred(from)),
    }
}

fn array_levels(t: &Type) -> usize {
    match t.item() {
        Some(item) => 1 + array_levels(item),
        None => 0,
    }
}

/// miniwdl's `_is_array_coercion`: promoting `T` to `Array[T]`.
fn is_array_coercion(value_type: &Type, expr_type: &Type) -> bool {
    value_type.is_array()
        && array_levels(value_type) > array_levels(expr_type)
        && !expr_type.is_any()
        && expr_type.to_string() != "Array[Any]"
}

fn is_nonempty_coercion(value_type: &Type, expr_type: &Type) -> bool {
    value_type.nonempty() && expr_type.is_array() && !expr_type.nonempty()
}

/// The first map type with keys other than `String` within `t`.
fn map_with_non_string_key(t: &Type) -> Option<Type> {
    if let Kind::Map { key, .. } = &t.kind
        && key.to_string() != "String"
    {
        return Some(t.clone());
    }
    t.parameters().iter().find_map(map_with_non_string_key)
}

/// UnusedDeclaration's exceptions: what looks like an index file, usually needed
/// alongside another file without being referenced, and inputs of dxWDL native
/// task stubs.
fn unused_ok(ex: &ExeCx, d: &Decl) -> bool {
    const INDEX_SUFFIXES: &[&str] = &[
        "index", "indexes", "indices", "idx", "tbi", "bai", "crai", "csi", "fai", "dict",
    ];
    let index_name = || {
        let name = d.name.to_lowercase();
        INDEX_SUFFIXES.iter().any(|s| name.ends_with(s))
    };
    let file = |t: &Type| matches!(t.kind, Kind::File);
    if (file(&d.ty) || d.ty.item().is_some_and(file)) && index_name() {
        return true;
    }
    if let Exe::Task(t) = ex.exe {
        let meta = |k: &str| t.meta.iter().find(|(n, _)| n == k).map(|(_, v)| v);
        if matches!(meta("type"), Some(MetaValue::String(s)) if s == "native")
            && meta("id").is_some_and(py_truthy)
        {
            return true;
        }
        if d.env && used_as_env_var(t, &d.name) {
            return true;
        }
    }
    false
}

/// Whether a task command appears to use an `env` declaration as an environment
/// variable: `$name` or `${name` in its text, not followed by a name character.
fn used_as_env_var(t: &Task, name: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    t.command.parts.iter().any(|part| {
        let StringPart::Text(text) = part else {
            return false;
        };
        text.match_indices('$').any(|(i, _)| {
            let rest = &text[i + 1..];
            let rest = rest.strip_prefix('{').unwrap_or(rest);
            rest.strip_prefix(name)
                .is_some_and(|after| !after.starts_with(word))
        })
    })
}

fn py_truthy(v: &MetaValue) -> bool {
    match v {
        MetaValue::Null => false,
        MetaValue::Boolean(b) => *b,
        MetaValue::Int(i) => *i != 0,
        MetaValue::Float(f) => *f != 0.0,
        MetaValue::String(s) => !s.is_empty(),
        MetaValue::Array(a) => !a.is_empty(),
        MetaValue::Object(o) => !o.is_empty(),
    }
}

/// miniwdl's `_util.strip_leading_whitespace`: remove the indentation common to
/// all non-blank lines, returning how many characters that was.
fn strip_leading_whitespace(text: &str) -> (usize, String) {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut to_strip: Option<usize> = None;
    for line in &lines {
        let n = line.chars().count();
        let content = line.trim_start_matches(py::is_space).chars().count();
        if content > 0 {
            to_strip = Some(to_strip.map_or(n - content, |w| w.min(n - content)));
        }
    }
    let Some(w) = to_strip.filter(|&w| w > 0) else {
        return (0, text.to_string());
    };
    let stripped: Vec<String> = lines
        .iter()
        .map(
            |line| match line.trim_start_matches(py::is_space).is_empty() {
                true => line.to_string(),
                false => line.chars().skip(w).collect(),
            },
        )
        .collect();
    (w, stripped.join("\n"))
}

/// miniwdl's `_util.parse_byte_size` (for sizes like `4G` or `1.5 TiB`), or `None`
/// where it raises an exception.
fn parse_byte_size(s: &str) -> Option<u64> {
    const UNITS: &[(&str, f64)] = &[
        ("B", 1.0),
        ("K", 1e3),
        ("KB", 1e3),
        ("Ki", 1024.0),
        ("KiB", 1024.0),
        ("M", 1e6),
        ("MB", 1e6),
        ("Mi", 1048576.0),
        ("MiB", 1048576.0),
        ("G", 1e9),
        ("GB", 1e9),
        ("Gi", 1073741824.0),
        ("GiB", 1073741824.0),
        ("T", 1e12),
        ("TB", 1e12),
        ("Ti", 1099511627776.0),
        ("TiB", 1099511627776.0),
    ];
    let s = py::strip(s);
    let mut n: Option<f64> = None;
    let mut unit = "";
    for (i, c) in s.char_indices() {
        if !(py::is_digit(c) || c == '.') {
            break;
        }
        // Python's float() of the digits and dots so far, which may fail
        let end = i + c.len_utf8();
        n = Some(py::parse_float(&s[..end]).ok()?);
        unit = s[end..].trim_start_matches(py::is_space);
    }
    let mut n = n?;
    if n != 0.0 && !unit.is_empty() {
        n *= UNITS.iter().find(|(u, _)| *u == unit)?.1;
    }
    // int() of an infinite float fails too
    (n.is_finite()).then_some(n as u64)
}

/// ShellCheck's JSON output on a task's command, or `None` if it failed, and how
/// much indentation was removed from the command first.
struct ShellChecked {
    col_offset: usize,
    output: Option<Vec<u8>>,
}

/// Run `shellcheck` on the command of each task in the document and its imports
/// (miniwdl's `CommandShellCheck`, which runs them one after another; we run them
/// in parallel).
fn shellcheck_tasks(doc: &Document) -> HashMap<*const (), ShellChecked> {
    fn tasks<'a>(doc: &'a Document, out: &mut Vec<&'a Task>) {
        for imp in &doc.imports {
            tasks(&imp.doc, out);
        }
        out.extend(doc.tasks.iter().map(|t| &**t));
    }
    let mut all = Vec::new();
    tasks(doc, &mut all);
    if all.is_empty() {
        return HashMap::new();
    }

    // the scripts, with a dummy value for each placeholder
    let mut rng = Rng::new();
    let scripts: Vec<(String, usize, String)> = all
        .iter()
        .map(|t| {
            let mut script = String::new();
            for part in &t.command.parts {
                match part {
                    StringPart::Text(text) => script.push_str(text),
                    StringPart::Placeholder(p) => {
                        script.push_str(&dummy_value(&mut rng, &p.expr.ty, p.pos))
                    }
                }
            }
            let (col_offset, script) = strip_leading_whitespace(&script);
            (t.name.clone(), col_offset, script)
        })
        .collect();

    let dir = std::env::temp_dir().join(format!(
        "ugc_shellcheck_{}_{}",
        std::process::id(),
        rng.next()
    ));
    let dir = std::fs::create_dir(&dir).ok().map(|_| dir);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(scripts.len());
    let mut outputs: Vec<Option<Vec<u8>>> = vec![None; scripts.len()];
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some((name, _, script)) = scripts.get(i) else {
                            break;
                        };
                        // each in its own directory, as tasks may share a name
                        let path = dir.as_ref().map(|d| d.join(i.to_string()).join(name));
                        done.push((i, path.and_then(|p| run_shellcheck(&p, script))));
                    }
                    done
                })
            })
            .collect();
        for h in handles {
            for (i, output) in h.join().expect("shellcheck worker") {
                outputs[i] = output;
            }
        }
    });
    if let Some(dir) = &dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    all.into_iter()
        .zip(scripts)
        .zip(outputs)
        .map(|((t, (_, col_offset, _)), output)| (key(t), ShellChecked { col_offset, output }))
        .collect()
}

/// shellcheck's JSON output for a script, written to `path`, or `None` if it
/// failed.
fn run_shellcheck(path: &Path, script: &str) -> Option<Vec<u8>> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::write(path, script).ok()?;
    let out = Process::new("shellcheck")
        .args(["-s", "bash", "-f", "json", "-e"])
        .arg("1009,1072,1083,2043,2050,2157,2193")
        .arg(path)
        .stderr(std::process::Stdio::inherit())
        .output()
        .ok()?;
    matches!(out.status.code(), Some(0 | 1)).then_some(out.stdout)
}

/// A value to substitute for a placeholder of type `ty` at `pos` that shellcheck
/// shouldn't complain about, of about the placeholder's length.
fn dummy_value(rng: &mut Rng, ty: &Type, pos: Pos) -> String {
    if let Some(item) = ty.item() {
        return dummy_value(rng, item, pos);
    }
    if matches!(ty.kind, Kind::Boolean) {
        return "false".to_string();
    }
    let len = (pos.end_column as i64 - pos.column as i64).max(1) as usize + 3;
    if matches!(ty.kind, Kind::Int | Kind::Float) {
        return "4".repeat(len);
    }
    (0..len)
        .map(|_| {
            let base = if rng.below(2) == 0 { b'A' } else { b'a' };
            (base + rng.below(26) as u8) as char
        })
        .collect()
}

/// A xorshift random number generator, for dummy values.
struct Rng(u64);

impl Rng {
    fn new() -> Rng {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        Rng((nanos ^ ((std::process::id() as u64) << 32)) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_sizes() {
        assert_eq!(parse_byte_size("4G"), Some(4_000_000_000));
        assert_eq!(parse_byte_size(" 1.5 GiB "), Some(1_610_612_736));
        assert_eq!(parse_byte_size("2000"), Some(2000));
        assert_eq!(parse_byte_size("0 XB"), Some(0));
        assert_eq!(parse_byte_size("4 GB x"), None);
        assert_eq!(parse_byte_size(".5G"), None);
        assert_eq!(parse_byte_size("1..5G"), None);
        assert_eq!(parse_byte_size("G"), None);
        assert_eq!(parse_byte_size(""), None);
        // digits of other scripts count, but superscripts don't
        assert_eq!(parse_byte_size("\u{663}G"), Some(3_000_000_000));
        assert_eq!(parse_byte_size("\u{b2}G"), None);
        assert_eq!(parse_byte_size("0\u{bd}"), Some(0));
    }

    #[test]
    fn leading_whitespace() {
        assert_eq!(
            strip_leading_whitespace("\n    a\n\n      b\n  "),
            (4, "\na\n\n  b\n  ".to_string())
        );
        assert_eq!(
            strip_leading_whitespace("a\n  b"),
            (0, "a\n  b".to_string())
        );
    }
}
