//! `ugc-wdl check`: load and lint documents and print an outline with the lint
//! warnings, with errors reported as `miniwdl check` reports them (its `check`,
//! `outline` and `print_error`).

use std::collections::HashSet;
use std::io::Write;
use std::process::ExitCode;
use std::rc::Rc;

use ugc_wdl_lang::lint::{self, Lint, Lints};
use ugc_wdl_lang::typed::{
    Call, Callee, Conditional, Decl, Document, Scatter, Task, Workflow, WorkflowNode,
};
use ugc_wdl_lang::types::{TypeError, UNRESOLVED_STRUCT};
use ugc_wdl_lang::{Error, ErrorKind, LoadError, LoadOptions};

use crate::cli::CheckArgs;

pub fn check(args: &CheckArgs) -> ExitCode {
    let options = LoadOptions {
        path: args
            .language
            .path
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        check_quant: !args.language.no_quant_check,
        no_outside_imports: args.language.no_outside_imports,
        ..LoadOptions::default()
    };
    let mut suppress: HashSet<&str> = args.suppress.iter().flat_map(|s| s.split(',')).collect();
    if args.no_shellcheck {
        suppress.insert("CommandShellCheck");
    }
    let shellcheck = !suppress.contains("CommandShellCheck") && lint::shellcheck_available();
    if args.input.is_some() && args.uris.len() > 1 {
        eprintln!("--input checks the inputs of one document; give just that one");
        return ExitCode::from(2);
    }
    let mut stdout = std::io::stdout().lock();
    let mut shown = 0;
    for uri in &args.uris {
        let doc = match ugc_wdl_lang::load(uri, &options) {
            Ok(doc) => doc,
            Err(e) => {
                let _ = stdout.flush();
                let mut report = Report::default();
                let status = report.top_level(&e, options.check_quant, true);
                let _ = std::io::stderr().write_all(report.text.as_bytes());
                return ExitCode::from(status);
            }
        };
        if args.digests {
            let mut lines = std::collections::BTreeSet::new();
            digests(&doc, &mut lines);
            for line in lines {
                let _ = writeln!(stdout, "{line}");
            }
            continue;
        }
        let lints = match lint::lint(&doc, shellcheck) {
            Ok(lints) => lints,
            Err(f) => {
                let _ = stdout.flush();
                eprintln!(
                    "({} Ln {} Col {}) {} (miniwdl's linter fails on this document too)",
                    f.uri, f.pos.line, f.pos.column, f.message
                );
                return ExitCode::from(1);
            }
        };
        let called = called(&doc);
        let mut outline = Outline {
            lints: &lints,
            suppress: &suppress,
            show_all: args.no_suppress,
            show_called: doc.workflow.is_some(),
            called: &called,
            shown: 0,
            out: String::new(),
        };
        outline.out.push_str(basename(uri));
        outline.out.push('\n');
        outline.outline(Node::Document(&doc), 0);
        shown += outline.shown;
        let _ = stdout.write_all(outline.out.as_bytes());
        if let Some(input) = &args.input {
            let _ = stdout.flush();
            if let Err(status) = check_inputs(&doc, input, args.task.as_deref()) {
                return status;
            }
        }
    }
    let _ = stdout.flush();
    if !suppress.contains("CommandShellCheck") && !shellcheck {
        eprintln!(
            "* Suggestion: install shellcheck (www.shellcheck.net) to check task commands. \
             (--suppress CommandShellCheck suppresses this message)"
        );
    }
    if args.strict && shown > 0 {
        return ExitCode::from(2);
    }
    ExitCode::SUCCESS
}

/// Check `input` (as `run --input`) for the document's workflow, or its task:
/// the same checks and errors as `run`, with File and Directory inputs that
/// must exist (anywhere, as `file_io.root` isn't read here).
fn check_inputs(doc: &Document, input: &str, task: Option<&str>) -> Result<(), ExitCode> {
    let input_args = crate::run::InputArgs {
        task,
        input: Some(input),
        check_required: true,
        ..Default::default()
    };
    match crate::run::runner_input(doc, &input_args, Some("/")) {
        Ok(_) => Ok(()),
        Err(stop) => {
            if stop.help
                && let Ok(exe) = crate::run::runner_exe(doc, task)
            {
                let sources = ugc_wdl_core::runtime::workflow::Sources::new(doc);
                crate::run::runner_input_help(&sources, exe);
            }
            Err(crate::run::input_failure(&stop.error))
        }
    }
}

/// "path<TAB>task|workflow NAME<TAB>digest" for each task and workflow in the
/// document and those it imports.
fn digests(doc: &Document, lines: &mut std::collections::BTreeSet<String>) {
    for task in &doc.tasks {
        lines.insert(format!(
            "{}\ttask {}\t{}",
            doc.abspath,
            task.name,
            task.digest()
        ));
    }
    if let Some(wf) = &doc.workflow {
        lines.insert(format!(
            "{}\tworkflow {}\t{}",
            doc.abspath,
            wf.name,
            wf.digest()
        ));
    }
    for imp in &doc.imports {
        digests(&imp.doc, lines);
    }
}

/// Error output in miniwdl's format.
#[derive(Default)]
pub(crate) struct Report {
    pub text: String,
    /// Whether a type mismatch shown would be accepted with `--no-quant-check`.
    pub quant_warning: bool,
    /// Whether miniwdl would have failed with an assertion deciding that, which
    /// it does when it needs the members of a struct type it doesn't know.
    pub crashed: bool,
}

impl Report {
    pub fn line(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
    }

    /// Report why the main document didn't load, returning the exit status.
    pub fn top_level(&mut self, e: &LoadError, check_quant: bool, version_hint: bool) -> u8 {
        match e {
            // miniwdl fails with a Python exception for these
            LoadError::Invalid(inv) if inv.errors.iter().any(|e| e.kind.is_fatal()) => {
                self.error(e);
                return 1;
            }
            LoadError::Download(d) => {
                // (the end of Python's traceback)
                self.line(&format!("{}: {}", d.class, d.message));
                return 1;
            }
            LoadError::Other(_) => {
                self.error(e);
                return 1;
            }
            _ => self.error(e),
        }
        if self.crashed {
            return 1;
        }
        if check_quant && self.quant_warning {
            self.line(
                "* Hint: for compatibility with older existing WDL code, try setting \
                 --no-quant-check to relax quantifier validation rules.",
            );
        }
        if let LoadError::Invalid(inv) = e
            && version_hint
            && inv.declared_version.is_none()
        {
            self.line("* Hint: document should begin with WDL version declaration");
        }
        2
    }

    /// miniwdl's `print_error`.
    fn error(&mut self, e: &LoadError) {
        match e {
            LoadError::Invalid(inv) => {
                for error in &inv.errors {
                    if self.crashed {
                        break;
                    }
                    self.line(&format!(
                        "({} Ln {} Col {}) {}",
                        inv.uri, error.pos.line, error.pos.column, error.message
                    ));
                    if !error.kind.is_fatal() {
                        self.excerpt(error, &inv.source);
                    }
                }
            }
            LoadError::Import(imp) => {
                self.line(&format!(
                    "({} Ln {} Col {}) {}",
                    imp.uri,
                    imp.pos.line,
                    imp.pos.column,
                    imp.message()
                ));
                match &imp.cause {
                    Some(cause) => self.error(cause),
                    None => self.line("None"),
                }
            }
            LoadError::NotFound(uri) => self.line(&ugc_wdl_lang::not_found_message(uri)),
            LoadError::Download(e) => self.line(&e.message),
            LoadError::Other(message) => self.line(message),
        }
    }

    /// The source line with the error, and carets under the error's span.
    pub fn excerpt(&mut self, error: &Error, source: &str) {
        let lines: Vec<&str> = source.split('\n').collect();
        let pos = error.pos;
        // line 0 (a whole-document error) shows the last line, as Python indexes
        let index = match pos.line {
            0 => lines.len() - 1,
            n => n as usize - 1,
        };
        let line: Vec<char> = lines
            .get(index)
            .unwrap_or(&"")
            .replace('\t', " ")
            .chars()
            .collect();
        self.line(&format!("    {}", line.iter().collect::<String>()));
        let column = pos.column as i64;
        let mut end_column = pos.end_column as i64;
        if pos.end_line > pos.line {
            end_column = line.len() as i64 + 1;
        }
        while end_column > column + 1
            && line
                .get((end_column - 2) as usize)
                .is_some_and(|&c| c == ' ')
        {
            end_column -= 1;
        }
        self.line(&format!(
            "    {}{}",
            " ".repeat((column - 1).max(0) as usize),
            "^".repeat((end_column - column).max(1) as usize)
        ));
        if error.kind == ErrorKind::StaticTypeMismatch
            && let Some(m) = &error.mismatch
        {
            match m.actual.check(&m.expected, false) {
                Ok(()) => self.quant_warning = true,
                Err(TypeError(Some(note))) if note == UNRESOLVED_STRUCT => self.crashed = true,
                Err(_) => {}
            }
        }
    }
}

/// Python's `os.path.basename`.
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The tasks and workflows called from the main workflow, directly or through
/// subworkflows, and the main workflow itself (miniwdl's `MarkCalled`).
fn called(doc: &Document) -> HashSet<*const ()> {
    fn visit(body: &[WorkflowNode], called: &mut HashSet<*const ()>) {
        for node in body {
            match node {
                WorkflowNode::Call(call) => match &call.callee {
                    Callee::Task(t) => {
                        called.insert(Rc::as_ptr(t).cast());
                    }
                    Callee::Workflow(w) => {
                        visit(&w.body, called);
                        called.insert(Rc::as_ptr(w).cast());
                    }
                },
                WorkflowNode::Scatter(s) => visit(&s.body, called),
                WorkflowNode::Conditional(c) => visit(&c.body, called),
                WorkflowNode::Decl(_) => {}
            }
        }
    }
    let mut called = HashSet::new();
    if let Some(wf) = &doc.workflow {
        called.insert(Rc::as_ptr(wf).cast());
        visit(&wf.body, &mut called);
    }
    called
}

/// A node of the outline.
#[derive(Clone, Copy)]
enum Node<'a> {
    Document(&'a Document),
    Workflow(&'a Rc<Workflow>),
    Task(&'a Rc<Task>),
    Decl(&'a Decl),
    Call(&'a Call),
    Scatter(&'a Scatter),
    Conditional(&'a Conditional),
}

/// miniwdl's `outline` of a document: its workflow, tasks and imports, with the
/// lint warnings about each node.
struct Outline<'a> {
    lints: &'a Lints,
    /// Linters whose warnings aren't shown.
    suppress: &'a HashSet<&'a str>,
    /// Whether to show warnings suppressed by comments.
    show_all: bool,
    show_called: bool,
    called: &'a HashSet<*const ()>,
    /// How many warnings were shown.
    shown: usize,
    out: String,
}

impl<'a> Outline<'a> {
    fn outline(&mut self, node: Node<'a>, level: usize) {
        let s = " ".repeat(level * 4);
        let lints = match node {
            Node::Document(d) => self.lints.of(d),
            Node::Workflow(w) => self.lints.of(&**w),
            Node::Task(t) => self.lints.of(&**t),
            Node::Decl(d) => self.lints.of(d),
            Node::Call(c) => self.lints.of(c),
            Node::Scatter(sc) => self.lints.of(sc),
            Node::Conditional(c) => self.lints.of(c),
        };
        // the node's warnings go just before the first thing under it
        let mut pending = Some(lints);
        let mut children: Vec<Node> = Vec::new();
        match node {
            Node::Document(doc) => {
                if let Some(wf) = &doc.workflow {
                    self.child(&mut pending, &s, Node::Workflow(wf), level);
                }
                let mut tasks: Vec<_> = doc.tasks.iter().collect();
                tasks.sort_by_key(|t| (!self.called.contains(&Rc::as_ptr(t).cast()), &t.name));
                for t in tasks {
                    self.child(&mut pending, &s, Node::Task(t), level);
                }
                let mut imports: Vec<_> = doc.imports.iter().collect();
                imports.sort_by_key(|imp| &imp.namespace);
                for imp in imports {
                    self.out.push_str(&format!(
                        "    {s}{} : {}\n",
                        imp.namespace,
                        basename(&imp.uri)
                    ));
                    self.child(&mut pending, &s, Node::Document(&imp.doc), level);
                }
            }
            Node::Workflow(wf) => {
                let not_called = self.not_called(Rc::as_ptr(wf).cast());
                self.out
                    .push_str(&format!("{s}workflow {}{not_called}\n", wf.name));
                children.extend(wf.inputs.iter().flatten().map(Node::Decl));
                children.extend(wf.body.iter().map(body_node));
                children.extend(wf.outputs.iter().flatten().map(Node::Decl));
            }
            Node::Task(t) => {
                let not_called = self.not_called(Rc::as_ptr(t).cast());
                self.out
                    .push_str(&format!("{s}task {}{not_called}\n", t.name));
                let decls = t.inputs.iter().flatten().chain(&t.postinputs);
                children.extend(decls.chain(&t.outputs).map(Node::Decl));
            }
            Node::Call(c) => {
                let id = c.callee_id.join(".");
                if Some(&c.name) != c.callee_id.last() {
                    self.out.push_str(&format!("{s}call {id} as {}\n", c.name));
                } else {
                    self.out.push_str(&format!("{s}call {id}\n"));
                }
            }
            Node::Scatter(sc) => {
                self.out.push_str(&format!("{s}scatter {}\n", sc.variable));
                children.extend(sc.body.iter().map(body_node));
            }
            Node::Conditional(c) => {
                self.out.push_str(&format!("{s}if\n"));
                children.extend(c.body.iter().map(body_node));
            }
            Node::Decl(_) => {}
        }
        for ch in children {
            self.child(&mut pending, &s, ch, level);
        }
        if let Some(lints) = pending {
            self.show(lints, &s);
        }
    }

    /// Show the node's warnings if not yet shown, then outline a child.
    fn child(&mut self, pending: &mut Option<&[Lint]>, s: &str, child: Node<'a>, level: usize) {
        if let Some(lints) = pending.take() {
            self.show(lints, s);
        }
        // declarations have no outline line of their own; their warnings go at
        // their parent's level
        let level = match child {
            Node::Decl(_) => level,
            _ => level + 1,
        };
        self.outline(child, level);
    }

    fn show(&mut self, lints: &[Lint], s: &str) {
        let mut lints: Vec<&Lint> = lints.iter().collect();
        lints.sort_by_key(|l| l.pos);
        for l in lints {
            if self.suppress.contains(l.linter) || (l.suppressed && !self.show_all) {
                continue;
            }
            let suppressed = if l.suppressed { " (suppressed)" } else { "" };
            self.out.push_str(&format!(
                "{s}    (Ln {}, Col {}) {}{suppressed}, {}\n",
                l.pos.line, l.pos.column, l.linter, l.message
            ));
            self.shown += 1;
        }
    }

    fn not_called(&self, node: *const ()) -> &'static str {
        if self.show_called && !self.called.contains(&node) {
            " (not called)"
        } else {
            ""
        }
    }
}

fn body_node(n: &WorkflowNode) -> Node<'_> {
    match n {
        WorkflowNode::Decl(d) => Node::Decl(d),
        WorkflowNode::Call(c) => Node::Call(c),
        WorkflowNode::Scatter(s) => Node::Scatter(s),
        WorkflowNode::Conditional(c) => Node::Conditional(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ugc_wdl_lang::Pos;

    #[test]
    fn excerpt_trims_trailing_spaces() {
        let mut r = Report::default();
        let pos = Pos {
            line: 2,
            column: 2,
            end_line: 2,
            end_column: 8,
        };
        let e = Error::new(ErrorKind::Validation, pos, "x");
        r.excerpt(&e, "a\n\tb c   \n");
        assert_eq!(r.text, "     b c   \n     ^^^\n");
    }

    #[test]
    fn excerpt_of_document_error_shows_last_line() {
        let mut r = Report::default();
        let e = Error::new(ErrorKind::Syntax, Pos::default(), "x");
        r.excerpt(&e, "version 9\ntask t {}\n");
        assert_eq!(r.text, "    \n    ^\n");
    }
}
