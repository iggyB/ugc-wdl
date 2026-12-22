//! Content digests of tasks and workflows (miniwdl's `Task.digest` and
//! `Workflow.digest`), which key the call cache: a hash of the source code minus
//! comments and blank lines, noting the WDL version, the struct types used and,
//! for a workflow, the digests of what it calls.

use std::collections::BTreeMap;

use crate::Pos;
use crate::ast::Comment;
use crate::py;
use crate::typed::{Command, Decl, Expr, ExprKind, StringPart, Task, Workflow, WorkflowNode};
use crate::types::{Kind, Type};

/// The parts of a document a digest depends on.
pub struct Source<'a> {
    lines: Vec<&'a str>,
    /// The column of the comment on each line, if any.
    comments: Vec<Option<u32>>,
    /// The version the document declares (miniwdl's `wdl_version`).
    declared_version: Option<&'a str>,
}

impl<'a> Source<'a> {
    pub fn new(text: &'a str, comments: &[Comment], declared_version: Option<&'a str>) -> Self {
        let lines: Vec<&str> = text.split('\n').collect();
        let mut columns = vec![None; lines.len()];
        for c in comments {
            if let Some(slot) = columns.get_mut(c.pos.line as usize - 1) {
                *slot = Some(c.pos.column);
            }
        }
        Source {
            lines,
            comments: columns,
            declared_version,
        }
    }
}

/// A task's digest. The digests of called tasks and workflows must be known
/// before a workflow's.
pub fn task_digest(source: &Source, task: &Task) -> String {
    let mut lines = header(source, describe_task_structs(task));
    lines.extend(excerpt(source, task.pos, &[task.command.pos]));
    digest_text(&lines.join("\n"))
}

/// A workflow's digest, given those of its callees.
pub fn workflow_digest(source: &Source, workflow: &Workflow) -> String {
    let mut lines = header(source, describe_workflow_structs(workflow));
    let mut calls = Vec::new();
    collect_calls(&workflow.body, &mut calls);
    for (callee_id, digest) in calls {
        lines.push(format!("# {callee_id} :: {digest}"));
    }
    lines.extend(excerpt(source, workflow.pos, &[]));
    digest_text(&lines.join("\n"))
}

fn header(source: &Source, structs: BTreeMap<String, String>) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(v) = source.declared_version.filter(|v| !v.is_empty()) {
        lines.push(format!("version {v}"));
    }
    for (name, type_id) in structs {
        lines.push(format!("# {name} :: {type_id}"));
    }
    lines
}

fn collect_calls(body: &[WorkflowNode], out: &mut Vec<(String, String)>) {
    for node in body {
        match node {
            WorkflowNode::Call(c) => {
                let digest = match &c.callee {
                    crate::typed::Callee::Task(t) => t.digest(),
                    crate::typed::Callee::Workflow(w) => w.digest(),
                };
                out.push((c.callee_id.join("."), digest.to_string()));
            }
            WorkflowNode::Scatter(s) => collect_calls(&s.body, out),
            WorkflowNode::Conditional(c) => collect_calls(&c.body, out),
            WorkflowNode::Decl(_) => {}
        }
    }
}

/// sha256, first 20 bytes, base32, lowercase.
fn digest_text(text: &str) -> String {
    base32_lower(&sha256(py::strip(text).as_bytes())[..20])
}

/// miniwdl's `_source_excerpt`: the lines `pos` covers, without comments, blank
/// lines and the whitespace around each line, except within `literals`.
fn excerpt(source: &Source, pos: Pos, literals: &[Pos]) -> Vec<String> {
    let clean = |line: u32, column: u32, end_column: Option<u32>| -> Vec<String> {
        let literal = literals
            .iter()
            .any(|lit| line >= lit.line && line <= lit.end_line);
        let mut end_column = end_column.map(i64::from);
        if let (Some(comment_column), false) = (source.comments[line as usize - 1], literal) {
            let before = i64::from(comment_column) - 1;
            end_column = Some(end_column.map_or(before, |e| e.min(before)));
        }
        let text: Vec<char> = source.lines[line as usize - 1].chars().collect();
        let start = (column as usize - 1).min(text.len());
        let end = end_column.map_or(text.len(), |e| (e.max(0) as usize).min(text.len()));
        let txt: String = text[start..end.max(start)].iter().collect();
        if literal {
            return vec![txt];
        }
        let txt = py::strip(&txt);
        if txt.is_empty() {
            vec![]
        } else {
            vec![txt.to_string()]
        }
    };
    if pos.end_line == pos.line {
        return clean(pos.line, pos.column, Some(pos.end_column));
    }
    let mut out = clean(pos.line, pos.column, None);
    for line in pos.line + 1..pos.end_line {
        out.extend(clean(line, 1, None));
    }
    out.extend(clean(pos.end_line, 1, Some(pos.end_column)));
    out
}

/// What [`describe_structs`] visits, as miniwdl's `_describe_struct_types` does.
enum Item<'a> {
    Type(&'a Type),
    /// An object's member type, which can't be borrowed from the shared cell.
    OwnedType(Type),
    Expr(&'a Expr),
    Decl(&'a Decl),
    Command(&'a Command),
    Node(&'a WorkflowNode),
}

fn describe_task_structs(task: &Task) -> BTreeMap<String, String> {
    let mut items: Vec<Item> = Vec::new();
    for d in task.inputs.iter().flatten() {
        items.push(Item::Decl(d));
    }
    for d in &task.postinputs {
        items.push(Item::Decl(d));
    }
    items.push(Item::Command(&task.command));
    for d in &task.outputs {
        items.push(Item::Decl(d));
    }
    for (_, e) in &task.runtime {
        items.push(Item::Expr(e));
    }
    describe_structs(items)
}

fn describe_workflow_structs(workflow: &Workflow) -> BTreeMap<String, String> {
    let mut items: Vec<Item> = Vec::new();
    for d in workflow.inputs.iter().flatten() {
        items.push(Item::Decl(d));
    }
    for n in &workflow.body {
        items.push(Item::Node(n));
    }
    for d in workflow.outputs.iter().flatten() {
        items.push(Item::Decl(d));
    }
    describe_structs(items)
}

/// The struct types used, by name, with their `type_id`s. Visits items last
/// first, as miniwdl does, so that when two types share a name the same one wins.
fn describe_structs(mut items: Vec<Item>) -> BTreeMap<String, String> {
    let mut structs = BTreeMap::new();
    while let Some(item) = items.pop() {
        match item {
            Item::Type(ty) => match &ty.kind {
                Kind::Struct { name, def } => {
                    structs.insert(name.clone(), def.type_id());
                }
                Kind::Array { item, .. } => items.push(Item::Type(item)),
                Kind::Map { key, value, .. } => {
                    items.push(Item::Type(key));
                    items.push(Item::Type(value));
                }
                Kind::Pair { left, right } => {
                    items.push(Item::Type(left));
                    items.push(Item::Type(right));
                }
                Kind::Object { members } => {
                    items.extend(
                        members
                            .get()
                            .iter()
                            .map(|(_, t)| Item::OwnedType(t.clone())),
                    );
                }
                _ => {}
            },
            Item::OwnedType(ty) => match &ty.kind {
                Kind::Struct { name, def } => {
                    structs.insert(name.clone(), def.type_id());
                }
                _ => items.extend(type_parameters(&ty).into_iter().map(Item::OwnedType)),
            },
            Item::Expr(e) => {
                if let ExprKind::Struct { .. } = &e.kind {
                    items.push(Item::Type(&e.ty));
                }
                expr_children(e, &mut items);
            }
            Item::Command(c) => string_children(&c.parts, &mut items),
            Item::Decl(d) => {
                items.push(Item::Type(&d.ty));
                if let Some(e) = &d.expr {
                    items.push(Item::Expr(e));
                }
            }
            Item::Node(n) => match n {
                WorkflowNode::Decl(d) => items.push(Item::Decl(d)),
                WorkflowNode::Scatter(s) => {
                    items.push(Item::Expr(&s.expr));
                    items.extend(s.body.iter().map(Item::Node));
                }
                WorkflowNode::Conditional(c) => {
                    items.push(Item::Expr(&c.expr));
                    items.extend(c.body.iter().map(Item::Node));
                }
                // a call's available inputs are bindings, which miniwdl's traversal
                // passes over; its outputs' types count
                WorkflowNode::Call(c) => {
                    for (_, t) in &c.callee.interface().outputs {
                        items.push(Item::Type(t));
                    }
                }
            },
        }
    }
    structs
}

/// Copies of a compound type's parameters (miniwdl's `Type.parameters`).
fn type_parameters(ty: &Type) -> Vec<Type> {
    match &ty.kind {
        Kind::Array { item, .. } => vec![(**item).clone()],
        Kind::Map { key, value, .. } => vec![(**key).clone(), (**value).clone()],
        Kind::Pair { left, right } => vec![(**left).clone(), (**right).clone()],
        Kind::Object { members } => members.get().iter().map(|(_, t)| t.clone()).collect(),
        _ => vec![],
    }
}

fn expr_children<'a>(e: &'a Expr, items: &mut Vec<Item<'a>>) {
    match &e.kind {
        ExprKind::String(s) => string_children(&s.parts, items),
        ExprKind::Array(xs) => items.extend(xs.iter().map(Item::Expr)),
        ExprKind::Pair(l, r) => {
            items.push(Item::Expr(l));
            items.push(Item::Expr(r));
        }
        ExprKind::Map(kvs) => {
            for (k, v) in kvs {
                items.push(Item::Expr(k));
                items.push(Item::Expr(v));
            }
        }
        ExprKind::Struct { members, .. } => {
            items.extend(members.iter().map(|(_, e)| Item::Expr(e)))
        }
        ExprKind::IfThenElse(c, t, f) => {
            items.push(Item::Expr(c));
            items.push(Item::Expr(t));
            items.push(Item::Expr(f));
        }
        ExprKind::Apply { args, .. } => items.extend(args.iter().map(Item::Expr)),
        ExprKind::Get { base, .. } => items.push(Item::Expr(base)),
        ExprKind::Boolean(_)
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Null
        | ExprKind::Ident { .. } => {}
    }
}

fn string_children<'a>(parts: &'a [StringPart], items: &mut Vec<Item<'a>>) {
    for p in parts {
        if let StringPart::Placeholder(ph) = p {
            items.push(Item::Expr(&ph.expr));
        }
    }
}

/// Lowercase base32 (RFC 4648 alphabet) without padding.
pub fn base32_lower(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::new();
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            out.push(ALPHABET[((buffer >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha256(&million)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn base32() {
        // Python: base64.b32encode(b"hello").decode().lower()
        assert_eq!(base32_lower(b"hello"), "nbswy3dp");
        assert_eq!(base32_lower(b"fooba"), "mzxw6ytb");
        assert_eq!(base32_lower(&[0xff; 15]).len(), 24);
        assert_eq!(base32_lower(&[0xff; 20]).len(), 32);
    }
}
