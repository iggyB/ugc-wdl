//! `run --dry-run`: the calls a workflow would make and what each waits on, as
//! text or as a Graphviz graph, from the same dependency graph the runner
//! schedules with.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;

use ugc_wdl_core::runtime::graph::{Graph, NodeKind};
use ugc_wdl_lang::Pos;
use ugc_wdl_lang::typed::{Callee, Document, Workflow};

use crate::run::Exe;

/// A call or section of the workflow body, in source order.
enum Item {
    Call {
        name: String,
        callee: String,
        workflow: bool,
        after: Vec<String>,
    },
    Section {
        /// "scatter (x in xs)" or "if (cond)"
        head: String,
        items: Vec<Item>,
    },
}

/// The plan of what `run` would do with `exe`, in `format` ("text" or "dot").
pub fn plan(doc: &Document, exe: Exe, format: &str) -> String {
    let wf = match exe {
        Exe::Workflow(wf) => wf,
        Exe::Task(task) => {
            return match format {
                "dot" => format!(
                    "digraph {} {{\n  node [shape=box];\n  {};\n}}\n",
                    quote(&task.name),
                    quote(&task.name)
                ),
                _ => format!("task {}\n", task.name),
            };
        }
    };
    let items = items(doc, wf);
    let mut out = String::new();
    match format {
        "dot" => {
            let _ = writeln!(out, "digraph {} {{", quote(&wf.name));
            out.push_str("  rankdir=LR;\n  node [shape=box];\n");
            let mut edges = String::new();
            let mut cluster = 0;
            dot(&items, 1, &mut cluster, &mut out, &mut edges);
            out.push_str(&edges);
            out.push_str("}\n");
        }
        _ => {
            let (calls, sections) = count(&items);
            let _ = writeln!(
                out,
                "workflow {}: {calls} call{} in source{}",
                wf.name,
                if calls == 1 { "" } else { "s" },
                if sections > 0 {
                    format!(", {sections} in scatter or if sections")
                } else {
                    String::new()
                }
            );
            let width = name_width(&items, 1);
            text(&items, 1, width, &mut out);
        }
    }
    out
}

fn items(doc: &Document, wf: &Workflow) -> Vec<Item> {
    let graph = Graph::new(wf);
    // each node's section, to add the dependencies of the sections around a node
    let mut parent: HashMap<usize, usize> = HashMap::new();
    for (i, node) in graph.nodes.iter().enumerate() {
        for &b in &node.body {
            parent.insert(b, i);
        }
    }
    let after = |start: usize| -> Vec<String> {
        let mut calls = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut todo: Vec<usize> = Vec::new();
        let mut n = start;
        loop {
            todo.extend(graph.nodes[n].deps.iter().filter_map(|d| graph.get(d)));
            match parent.get(&n) {
                Some(&p) => n = p,
                None => break,
            }
        }
        while let Some(n) = todo.pop() {
            if !seen.insert(n) {
                continue;
            }
            match graph.nodes[n].kind {
                NodeKind::Call(c) => {
                    calls.insert(c.name.clone());
                }
                NodeKind::Gather { referee, .. } => todo.push(referee),
                _ => {
                    let mut m = n;
                    loop {
                        todo.extend(graph.nodes[m].deps.iter().filter_map(|d| graph.get(d)));
                        match parent.get(&m) {
                            Some(&p) => m = p,
                            None => break,
                        }
                    }
                }
            }
        }
        calls.into_iter().collect()
    };
    fn walk(
        graph: &Graph,
        nodes: &[usize],
        source: &[&str],
        after: &dyn Fn(usize) -> Vec<String>,
    ) -> Vec<Item> {
        let mut out = Vec::new();
        for &n in nodes {
            match graph.nodes[n].kind {
                NodeKind::Call(c) => out.push(Item::Call {
                    name: c.name.clone(),
                    callee: c.callee_id.join("."),
                    workflow: matches!(c.callee, Callee::Workflow(_)),
                    after: after(n),
                }),
                NodeKind::Scatter(s) => out.push(Item::Section {
                    head: format!("scatter ({} in {})", s.variable, slice(source, s.expr.pos)),
                    items: walk(graph, &graph.nodes[n].body, source, after),
                }),
                NodeKind::Conditional(c) => out.push(Item::Section {
                    head: format!("if ({})", slice(source, c.expr.pos)),
                    items: walk(graph, &graph.nodes[n].body, source, after),
                }),
                _ => {}
            }
        }
        out
    }
    let source: Vec<&str> = doc.source.lines().collect();
    walk(&graph, &graph.top, &source, &after)
}

/// The source text at `pos` (lines and columns from 1, end exclusive), on one
/// line.
fn slice(source: &[&str], pos: Pos) -> String {
    let (l0, l1) = (pos.line as usize, pos.end_line as usize);
    if l0 == 0 || l1 < l0 || l1 > source.len() {
        return "...".into();
    }
    let mut parts = Vec::new();
    for l in l0..=l1 {
        let line: Vec<char> = source[l - 1].chars().collect();
        let from = if l == l0 { pos.column as usize - 1 } else { 0 };
        let to = if l == l1 {
            (pos.end_column as usize - 1).min(line.len())
        } else {
            line.len()
        };
        parts.push(
            line[from.min(to)..to]
                .iter()
                .collect::<String>()
                .trim()
                .to_string(),
        );
    }
    parts.join(" ")
}

fn count(items: &[Item]) -> (usize, usize) {
    let mut calls = 0;
    let mut in_sections = 0;
    for item in items {
        match item {
            Item::Call { .. } => calls += 1,
            Item::Section { items, .. } => {
                let (c, _) = count(items);
                calls += c;
                in_sections += c;
            }
        }
    }
    (calls, in_sections)
}

fn name_width(items: &[Item], depth: usize) -> usize {
    items
        .iter()
        .map(|item| match item {
            Item::Call { name, .. } => 2 * depth + 5 + name.chars().count(),
            Item::Section { items, .. } => name_width(items, depth + 1),
        })
        .max()
        .unwrap_or(0)
}

fn text(items: &[Item], depth: usize, width: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    for item in items {
        match item {
            Item::Call {
                name,
                callee,
                workflow,
                after,
            } => {
                let head = format!("{indent}call {name}");
                let mut line = format!(
                    "{head:width$}  {} {callee}",
                    if *workflow { "workflow" } else { "task" }
                );
                if !after.is_empty() {
                    let _ = write!(line, "  after {}", after.join(", "));
                }
                out.push_str(&line);
                out.push('\n');
            }
            Item::Section { head, items } => {
                let _ = writeln!(out, "{indent}{head}");
                text(items, depth + 1, width, out);
            }
        }
    }
}

fn dot(items: &[Item], depth: usize, cluster: &mut usize, out: &mut String, edges: &mut String) {
    let indent = "  ".repeat(depth);
    for item in items {
        match item {
            Item::Call {
                name,
                callee,
                workflow,
                after,
            } => {
                let label = if name == callee {
                    name.clone()
                } else {
                    format!("{name}\n{callee}")
                };
                let _ = writeln!(
                    out,
                    "{indent}{} [label={}{}];",
                    quote(name),
                    quote(&label),
                    if *workflow { ", peripheries=2" } else { "" }
                );
                for a in after {
                    let _ = writeln!(edges, "  {} -> {};", quote(a), quote(name));
                }
            }
            Item::Section { head, items } => {
                let _ = writeln!(out, "{indent}subgraph cluster_{cluster} {{");
                *cluster += 1;
                let _ = writeln!(out, "{indent}  label={}; style=dashed;", quote(head));
                dot(items, depth + 1, cluster, out, edges);
                let _ = writeln!(out, "{indent}}}");
            }
        }
    }
}

/// A Graphviz ID: a double-quoted string.
fn quote(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_of(src: &str, format: &str) -> String {
        let dir = std::env::temp_dir().join(format!("ugc-plan-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("w-{format}.wdl"));
        std::fs::write(&path, src).unwrap();
        let doc = ugc_wdl_lang::load(path.to_str().unwrap(), &Default::default()).expect("loads");
        let wf = doc.workflow.as_ref().expect("workflow");
        plan(&doc, Exe::Workflow(wf), format)
    }

    const WDL: &str = r#"version 1.1
task t { input { Int x = 0 } command {} output { Int y = x } }
workflow w {
  input { Array[Int] xs  Boolean go = true }
  call t as first
  Int n = first.y + 1
  scatter (x in
           xs) {
    call t as each { input: x = x + n }
  }
  if (go && length(each.y) > 0) {
    call t as last
  }
  call t as final after last
}
"#;

    #[test]
    fn text() {
        assert_eq!(
            plan_of(WDL, "text"),
            "workflow w: 4 calls in source, 2 in scatter or if sections
  call first   task t
  scatter (x in xs)
    call each  task t  after first
  if (go && length(each.y) > 0)
    call last  task t  after each
  call final   task t  after last
"
        );
    }

    #[test]
    fn dot() {
        assert_eq!(
            plan_of(WDL, "dot"),
            r#"digraph "w" {
  rankdir=LR;
  node [shape=box];
  "first" [label="first\nt"];
  subgraph cluster_0 {
    label="scatter (x in xs)"; style=dashed;
    "each" [label="each\nt"];
  }
  subgraph cluster_1 {
    label="if (go && length(each.y) > 0)"; style=dashed;
    "last" [label="last\nt"];
  }
  "final" [label="final\nt"];
  "first" -> "each";
  "each" -> "last";
  "last" -> "final";
}
"#
        );
    }
}
