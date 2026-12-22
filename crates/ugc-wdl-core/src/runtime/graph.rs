//! Workflow dependency graphs (miniwdl's `WorkflowNode` ids and
//! `workflow_node_dependencies`, `Gather` nodes and `WorkflowOutputs`).

use std::collections::{BTreeSet, HashMap};

use ugc_wdl_lang::typed::{
    Call, Conditional, Decl, Expr, ExprKind, Referee, Scatter, StringPart, Workflow, WorkflowNode,
};

/// Call `f` on an expression and each of its subexpressions.
pub fn visit_expr(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match &e.kind {
        ExprKind::String(s) => {
            for part in &s.parts {
                if let StringPart::Placeholder(p) = part {
                    visit_expr(&p.expr, f);
                }
            }
        }
        ExprKind::Array(items) => items.iter().for_each(|x| visit_expr(x, f)),
        ExprKind::Pair(l, r) => {
            visit_expr(l, f);
            visit_expr(r, f);
        }
        ExprKind::Map(items) => {
            for (k, v) in items {
                visit_expr(k, f);
                visit_expr(v, f);
            }
        }
        ExprKind::Struct { members, .. } => members.iter().for_each(|(_, x)| visit_expr(x, f)),
        ExprKind::IfThenElse(c, t, e) => {
            visit_expr(c, f);
            visit_expr(t, f);
            visit_expr(e, f);
        }
        ExprKind::Apply { args, .. } => args.iter().for_each(|x| visit_expr(x, f)),
        ExprKind::Get { base, .. } => visit_expr(base, f),
        ExprKind::Boolean(_)
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Null
        | ExprKind::Ident { .. } => {}
    }
}

/// The declarations and calls an expression refers to, in order (scatter
/// variables aside).
pub fn expr_referees(e: &Expr) -> Vec<Referee> {
    let mut ans = Vec::new();
    visit_expr(e, &mut |x| {
        if let ExprKind::Ident {
            referee: Some(r), ..
        } = &x.kind
        {
            ans.push(*r);
        }
    });
    ans
}

/// What a node of the workflow graph does.
#[derive(Debug, Clone, Copy)]
pub enum NodeKind<'w> {
    /// A declaration among the inputs, in the body, or (`output`) among the
    /// outputs.
    Decl {
        decl: &'w Decl,
        output: bool,
    },
    Call(&'w Call),
    Scatter(&'w Scatter),
    Conditional(&'w Conditional),
    /// Gathers the values of `referee` (a node in the section's body, or a
    /// gather of a section within it) into an array (scatter) or an optional
    /// value (conditional). `final_referee` is the declaration or call at the
    /// end of the chain.
    Gather {
        section: usize,
        referee: usize,
        final_referee: usize,
    },
    /// Assembles the workflow's outputs.
    Outputs,
}

/// A workflow graph node, a template for the jobs made from it.
#[derive(Debug, Clone)]
pub struct Node<'w> {
    pub id: String,
    pub kind: NodeKind<'w>,
    /// Ids of the nodes this one depends on.
    pub deps: BTreeSet<String>,
    /// The number of scatter sections the node is in.
    pub scatter_depth: usize,
    /// For a scatter or conditional section: the nodes of its body.
    pub body: Vec<usize>,
    /// For a scatter or conditional section: its gathers, in miniwdl's order.
    pub gathers: Vec<usize>,
}

/// The dependency graph of a workflow.
#[derive(Debug)]
pub struct Graph<'w> {
    pub nodes: Vec<Node<'w>>,
    by_id: HashMap<String, usize>,
    /// The nodes scheduled when the workflow starts: inputs, top-level body
    /// nodes and outputs, then the `outputs` node.
    pub top: Vec<usize>,
}

/// Where a declaration or call is: its node and the sections around it.
#[derive(Clone)]
struct Place {
    node: usize,
    sections: Vec<usize>,
}

struct Builder<'w> {
    nodes: Vec<Node<'w>>,
    /// Declarations and calls by [`Referee::id`].
    places: HashMap<usize, Place>,
    calls_by_name: HashMap<&'w str, usize>,
    /// (node, the sections around it) to fill in dependencies for, once all
    /// places are known.
    pending: Vec<(usize, Vec<usize>)>,
}

impl<'w> Builder<'w> {
    fn add(&mut self, id: String, kind: NodeKind<'w>, sections: &[usize]) -> usize {
        let scatter_depth = sections
            .iter()
            .filter(|&&s| matches!(self.nodes[s].kind, NodeKind::Scatter(_)))
            .count();
        self.nodes.push(Node {
            id,
            kind,
            deps: BTreeSet::new(),
            scatter_depth,
            body: Vec::new(),
            gathers: Vec::new(),
        });
        let n = self.nodes.len() - 1;
        self.pending.push((n, sections.to_vec()));
        n
    }

    fn decl(&mut self, decl: &'w Decl, output: bool, sections: &[usize]) -> usize {
        let prefix = if output { "output-" } else { "decl-" };
        let n = self.add(
            format!("{prefix}{}", decl.name),
            NodeKind::Decl { decl, output },
            sections,
        );
        self.places.insert(
            decl.id,
            Place {
                node: n,
                sections: sections.to_vec(),
            },
        );
        n
    }

    fn body_node(&mut self, node: &'w WorkflowNode, sections: &[usize]) -> usize {
        match node {
            WorkflowNode::Decl(d) => self.decl(d, false, sections),
            WorkflowNode::Call(c) => {
                let n = self.add(format!("call-{}", c.name), NodeKind::Call(c), sections);
                self.places.insert(
                    c.id,
                    Place {
                        node: n,
                        sections: sections.to_vec(),
                    },
                );
                self.calls_by_name.insert(&c.name, n);
                n
            }
            WorkflowNode::Scatter(s) => {
                let id = format!("scatter-L{}C{}-{}", s.pos.line, s.pos.column, s.variable);
                let n = self.add(id, NodeKind::Scatter(s), sections);
                self.section_body(n, &s.body, sections);
                n
            }
            WorkflowNode::Conditional(c) => {
                let id = format!("if-L{}C{}", c.pos.line, c.pos.column);
                let n = self.add(id, NodeKind::Conditional(c), sections);
                self.section_body(n, &c.body, sections);
                n
            }
        }
    }

    fn section_body(&mut self, section: usize, body: &'w [WorkflowNode], sections: &[usize]) {
        let mut inner = sections.to_vec();
        inner.push(section);
        let mut members = Vec::new();
        for node in body {
            members.push(self.body_node(node, &inner));
        }
        // gathers: of each declaration and call, and of each gather of a
        // section within
        let mut gathers = Vec::new();
        for &m in &members {
            let referees: Vec<usize> = match self.nodes[m].kind {
                NodeKind::Decl { .. } | NodeKind::Call(_) => vec![m],
                NodeKind::Scatter(_) | NodeKind::Conditional(_) => self.nodes[m].gathers.clone(),
                _ => unreachable!("not in a section body"),
            };
            for referee in referees {
                let final_referee = match self.nodes[referee].kind {
                    NodeKind::Gather { final_referee, .. } => final_referee,
                    _ => referee,
                };
                let id = format!("gather-{}", self.nodes[referee].id);
                let g = self.add(
                    id,
                    NodeKind::Gather {
                        section,
                        referee,
                        final_referee,
                    },
                    sections,
                );
                gathers.push(g);
            }
        }
        self.nodes[section].body = members;
        self.nodes[section].gathers = gathers;
    }

    /// The id of the node that provides `place`'s values to a node in
    /// `sections`: the place itself, or the gather of it from the outermost
    /// section the two don't share.
    fn provider(&self, place: &Place, sections: &[usize]) -> String {
        let common = place
            .sections
            .iter()
            .zip(sections)
            .take_while(|(a, b)| a == b)
            .count();
        let levels = place.sections.len() - common;
        format!("{}{}", "gather-".repeat(levels), self.nodes[place.node].id)
    }

    fn expr_deps(&self, e: &Expr, sections: &[usize], deps: &mut BTreeSet<String>) {
        for r in expr_referees(e) {
            if let Some(place) = self.places.get(&r.id) {
                deps.insert(self.provider(place, sections));
            }
        }
    }

    fn fill_deps(&mut self) {
        for (n, sections) in std::mem::take(&mut self.pending) {
            let mut deps = BTreeSet::new();
            match self.nodes[n].kind {
                NodeKind::Decl { decl, .. } => {
                    if let Some(e) = &decl.expr {
                        self.expr_deps(e, &sections, &mut deps);
                    }
                }
                NodeKind::Call(call) => {
                    for name in &call.after {
                        if let Some(&c) = self.calls_by_name.get(name.as_str()) {
                            let place = match self.nodes[c].kind {
                                NodeKind::Call(c) => self.places[&c.id].clone(),
                                _ => unreachable!(),
                            };
                            deps.insert(self.provider(&place, &sections));
                        }
                    }
                    for (_, e) in &call.inputs {
                        self.expr_deps(e, &sections, &mut deps);
                    }
                }
                NodeKind::Scatter(s) => self.expr_deps(&s.expr, &sections, &mut deps),
                NodeKind::Conditional(c) => self.expr_deps(&c.expr, &sections, &mut deps),
                NodeKind::Gather { referee, .. } => {
                    deps.insert(self.nodes[referee].id.clone());
                }
                NodeKind::Outputs => {}
            }
            self.nodes[n].deps = deps;
        }
    }
}

impl<'w> Graph<'w> {
    pub fn new(workflow: &'w Workflow) -> Graph<'w> {
        let mut b = Builder {
            nodes: Vec::new(),
            places: HashMap::new(),
            calls_by_name: HashMap::new(),
            pending: Vec::new(),
        };
        let mut top = Vec::new();
        for d in workflow.inputs.iter().flatten() {
            top.push(b.decl(d, false, &[]));
        }
        let mut body = Vec::new();
        for node in &workflow.body {
            body.push(b.body_node(node, &[]));
        }
        top.extend(&body);
        let mut output_nodes = Vec::new();
        for d in workflow.outputs.iter().flatten() {
            output_nodes.push(b.decl(d, true, &[]));
        }
        top.extend(&output_nodes);
        b.fill_deps();

        // the outputs node: on the output declarations, or with no output
        // section, on the top-level calls and gathers of calls
        let mut deps = BTreeSet::new();
        if workflow.outputs.is_some() {
            deps.extend(output_nodes.iter().map(|&n| b.nodes[n].id.clone()));
        } else {
            for &n in &body {
                match b.nodes[n].kind {
                    NodeKind::Call(_) => {
                        deps.insert(b.nodes[n].id.clone());
                    }
                    NodeKind::Scatter(_) | NodeKind::Conditional(_) => {
                        for &g in &b.nodes[n].gathers {
                            if let NodeKind::Gather { final_referee, .. } = b.nodes[g].kind
                                && matches!(b.nodes[final_referee].kind, NodeKind::Call(_))
                            {
                                deps.insert(b.nodes[g].id.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        b.nodes.push(Node {
            id: "outputs".into(),
            kind: NodeKind::Outputs,
            deps,
            scatter_depth: 0,
            body: Vec::new(),
            gathers: Vec::new(),
        });
        top.push(b.nodes.len() - 1);

        let by_id = b
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
        Graph {
            nodes: b.nodes,
            by_id,
            top,
        }
    }

    /// The node with the given id.
    pub fn get(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph_of(src: &str) -> Vec<(String, Vec<String>, usize)> {
        let dir = std::env::temp_dir().join(format!("ugc-graph-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("w.wdl");
        std::fs::write(&path, src).unwrap();
        let doc = ugc_wdl_lang::load(path.to_str().unwrap(), &Default::default()).expect("loads");
        let wf = doc.workflow.clone().expect("workflow");
        let g = Graph::new(&wf);
        g.nodes
            .iter()
            .map(|n| {
                (
                    n.id.clone(),
                    n.deps.iter().cloned().collect(),
                    n.scatter_depth,
                )
            })
            .collect()
    }

    #[test]
    fn nested_sections() {
        let nodes = graph_of(
            r#"version 1.0
task t { input { Int x } command {} output { Int y = x } }
workflow w {
  input { Int n = 2 }
  scatter (i in range(n)) {
    scatter (j in range(i)) {
      call t { input: x = i + j }
      Int d = t.y
    }
    Array[Int] e = d
    if (i > 0) { call t as u { input: x = length(d) } }
  }
  output { Array[Array[Int]] out = t.y  Array[Int?] v = u.y }
}
"#,
        );
        let find = |id: &str| nodes.iter().find(|n| n.0 == id).expect(id).clone();
        assert_eq!(find("scatter-L5C3-i").1, vec!["decl-n".to_string()]);
        assert_eq!(find("scatter-L5C3-i").2, 0);
        assert_eq!(find("scatter-L6C5-j").2, 1);
        assert_eq!(find("call-t").1, Vec::<String>::new());
        assert_eq!(find("call-t").2, 2);
        assert_eq!(find("decl-d").1, vec!["call-t".to_string()]);
        assert_eq!(find("decl-e").1, vec!["gather-decl-d".to_string()]);
        assert_eq!(find("gather-decl-d").2, 1);
        assert_eq!(find("gather-gather-decl-d").2, 0);
        assert_eq!(find("call-u").1, vec!["gather-decl-d".to_string()]);
        assert_eq!(find("call-u").2, 1);
        assert_eq!(
            find("gather-gather-call-u").1,
            vec!["gather-call-u".to_string()]
        );
        assert_eq!(
            find("output-out").1,
            vec!["gather-gather-call-t".to_string()]
        );
        assert_eq!(
            find("outputs").1,
            vec!["output-out".to_string(), "output-v".to_string()]
        );
    }
}
