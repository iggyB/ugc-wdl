//! Parser behaviour checked against miniwdl 1.15.0. Error positions and classes are
//! the ones miniwdl reports for the same input.

use ugc_wdl_lang::ast::*;
use ugc_wdl_lang::{ErrorKind, Version, parse_document};

fn parse(text: &str) -> Document {
    parse_document(text, None).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

/// The error class and `line:column` miniwdl reports.
fn error(text: &str) -> (ErrorKind, String, String) {
    let e = parse_document(text, None).expect_err(text);
    (
        e.kind,
        format!("{}:{}", e.pos.line, e.pos.column),
        e.message,
    )
}

const DOC: &str = r#"version 1.1
# a comment
import "https://example.org/lib.v2.wdl?x=y" alias Old as New

struct Sample {
  String name
  Array[File]+? reads
}

task align {
  input {
    File fastq
    Int threads = 4
  }
  String prefix = basename(fastq, ".fq")
  command <<<
    aligner -t ~{threads} ~{sep=" " [prefix, "x"]} > out.bam
  >>>
  output {
    File bam = "out.bam"
  }
  runtime {
    cpu: 1
    memory: "4G"
    cpu: threads
  }
  meta {
    output: "keyword as a meta key"
    tags: ["a", -2, 1.5e3, true, None, {x: 1}]
  }
}

workflow main {
  input {
    Sample s
  }
  scatter (f in s.reads) {
    call align as a1 after prep { input: fastq = f, threads }
  }
  if (length(s.reads) > 0 && true) {
    String msg = "n=~{1 + 2} ${s.name}"
  }
  output {
    Array[File] bams = a1.bam
  }
}
"#;

#[test]
fn document_structure() {
    let doc = parse(DOC);
    assert_eq!(doc.version, Version::V1_1);
    assert_eq!(doc.declared_version.as_deref(), Some("1.1"));
    assert_eq!(doc.comments.len(), 1);
    assert_eq!(doc.comments[0].text, "# a comment");
    assert_eq!(doc.comments[0].pos.line, 2);

    let import = &doc.imports[0];
    assert_eq!(import.namespace, "lib");
    assert_eq!(import.aliases, vec![("Old".to_string(), "New".to_string())]);

    let s = &doc.structs[0];
    assert_eq!(s.name, "Sample");
    let reads = &s.members[1].1;
    assert!(reads.optional);
    assert!(matches!(reads.kind, TypeKind::Array { nonempty: true, .. }));

    let task = &doc.tasks[0];
    assert_eq!(task.inputs.as_ref().unwrap().len(), 2);
    assert_eq!(task.postinputs[0].name, "prefix");
    assert!(task.command.heredoc);
    // a repeated runtime key keeps its first place and its last value
    let keys: Vec<&str> = task.runtime.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["cpu", "memory"]);
    assert!(matches!(&task.runtime[0].1.kind, ExprKind::LeftName(n) if n == "threads"));
    assert_eq!(task.meta[0].0, "output");
    let MetaValue::Array(tags) = &task.meta[1].1 else {
        panic!()
    };
    assert_eq!(tags[1], MetaValue::Int(-2));
    assert_eq!(tags[2], MetaValue::Float(1500.0));
    assert_eq!(tags[4], MetaValue::Null);

    let wf = doc.workflow.as_ref().unwrap();
    let WorkflowNode::Scatter(scatter) = &wf.body[0] else {
        panic!()
    };
    let WorkflowNode::Call(call) = &scatter.body[0] else {
        panic!()
    };
    assert_eq!(call.callee, ["align"]);
    assert_eq!(call.alias.as_deref(), Some("a1"));
    assert_eq!(call.after, ["prep"]);
    assert!(matches!(&call.inputs[1].1.kind, ExprKind::Ident(n) if n == "threads"));
}

#[test]
fn placeholders() {
    let doc = parse(DOC);
    let WorkflowNode::Conditional(cond) = &doc.workflow.as_ref().unwrap().body[1] else {
        panic!()
    };
    let WorkflowNode::Decl(msg) = &cond.body[0] else {
        panic!()
    };
    let ExprKind::String(s) = &msg.expr.as_ref().unwrap().kind else {
        panic!()
    };
    assert_eq!(s.quote, '"');
    assert!(matches!(&s.parts[0], StringPart::Text(t) if t == "n="));
    // `+` inside a placeholder is miniwdl's `_interpolation_add`
    let StringPart::Placeholder(p) = &s.parts[1] else {
        panic!()
    };
    assert!(
        matches!(&p.expr.kind, ExprKind::Apply { function, .. } if function == "_interpolation_add")
    );

    let command = &doc.tasks[0].command;
    let options: Vec<_> = command
        .parts
        .iter()
        .filter_map(|p| match p {
            StringPart::Placeholder(p) => Some(p.options.clone()),
            StringPart::Text(_) => None,
        })
        .collect();
    assert_eq!(
        options[1],
        vec![(
            "sep".to_string(),
            PlaceholderOption::String(" ".to_string())
        )]
    );
}

#[test]
fn contextual_keywords() {
    // Lark lexes `taskfoo` as `task foo` where no name can follow
    let doc = parse("version 1.1\ntaskfoo { command {} }\n");
    assert_eq!(doc.tasks[0].name, "foo");
    assert_eq!(
        error("version 1.1\ntask t { input { Int input } command {} }\n"),
        (
            ErrorKind::Syntax,
            "2:18".into(),
            "unexpected keyword input".into()
        )
    );
}

#[test]
fn version_differences() {
    assert_eq!(
        error("version 1.1\nworkflow w { call t { x = 1 } }\n"),
        (
            ErrorKind::Syntax,
            "2:23".into(),
            "WDL 1.1 calls require input: keyword".into()
        )
    );
    parse("version 1.0\nworkflow w { call t { input: x = 1 } }\n");
    // no call input shorthand or string placeholder options in 1.0
    assert_eq!(
        error("version 1.0\nworkflow w { call t { input: x } }\n").1,
        "2:32"
    );
    assert_eq!(
        error("version 1.0\nworkflow w { String s = \"~{sep=',' x}\" }\n").1,
        "2:31"
    );
}

#[test]
fn checks() {
    let cases = [
        (
            "version 1.1\nworkflow w { String s = \"\\x4\" }\n",
            ErrorKind::Syntax,
            "2:25",
        ),
        (
            "version 1.1\ntask t { input {} input {} command {} }\n",
            ErrorKind::MultipleDefinitions,
            "2:1",
        ),
        (
            "version 1.1\ntask t { command {} runtime {} runtime {} }\n",
            ErrorKind::MultipleDefinitions,
            "2:1",
        ),
        (
            "version 1.1\nworkflow w { Int+ x }\n",
            ErrorKind::InvalidType,
            "2:14",
        ),
        (
            "version 1.1\nworkflow w { Map[Int] x }\n",
            ErrorKind::InvalidType,
            "2:14",
        ),
        (
            "version 1.1\nworkflow w { String s = \"~{foo=1 x}\" }\n",
            ErrorKind::Validation,
            "2:28",
        ),
        (
            "version 1.1\nworkflow w { String s = \"~{sep=',' sep=';' x}\" }\n",
            ErrorKind::MultipleDefinitions,
            "2:28",
        ),
        (
            "version 1.1\nworkflow w { Foo x = Foo { a: 1, a: 2 } }\n",
            ErrorKind::MultipleDefinitions,
            "2:22",
        ),
        (
            "version 1.1\nimport \"https://x/1lib.wdl\"\n",
            ErrorKind::Syntax,
            "2:1",
        ),
        (
            "version 1.1\nworkflow a {}\nworkflow b {}\n",
            ErrorKind::MultipleDefinitions,
            "1:1",
        ),
        (
            "version 1.1\nstruct S { Int a  Int a }\n",
            ErrorKind::MultipleDefinitions,
            "2:1",
        ),
        (
            "version 1.1\nworkflow w { Int x = 1 @ }\n",
            ErrorKind::Syntax,
            "2:24",
        ),
        ("version 1.1\nworkflow w {\n", ErrorKind::Syntax, "2:12"),
    ];
    for (text, kind, pos) in cases {
        let (k, p, _) = error(text);
        assert_eq!((k, p.as_str()), (kind, pos), "{text}");
    }
    parse("version 1.1\nworkflow w { String s = \"\\.bam$\" }\n");
}

#[test]
fn versions() {
    assert_eq!(
        error("version 9.9\n").2,
        "unknown WDL version 9.9; choices: draft-2, 1.0, 1.1, development, 1.2"
    );
    assert!(
        error("workflow w {}\n")
            .2
            .contains("draft-2 is not supported yet")
    );
    let empty = parse(" \n\t\n");
    assert_eq!(empty.version, Version::Draft2);
    // CRLF input is normalized by source_text; a missing final newline is fine
    let text = ugc_wdl_lang::source_text(b"version 1.0\r\nworkflow w {}").unwrap();
    parse(&text);
}

#[test]
fn expressions_print_as_in_miniwdl() {
    // miniwdl's str() of the expression (as `run` shows input defaults)
    for (text, printed) in [
        ("(if a then 1 else 2) + 3", "(if a then 1 else 2) + 3"),
        ("3 + (if a then 1 else 2)", "3 + if a then 1 else 2"),
        ("!(a && b) || !c", "!(a && b) || !c"),
        ("x[i + 1]", "x[(i + 1)]"),
        ("f(1, 2 * 3)", "f(1,(2 * 3))"),
        (r#""a~{sep=", " xs}b" + 'c'"#, r#""a~{sep=", " xs}b" + 'c'"#),
        ("object { a: 1.0e2, b: None }", r#"{"a": 100.0, "b": None}"#),
        ("(1, [true])", "(1, [true])"),
        (r#"{"k": -1}"#, r#"{"k": -1}"#),
        ("p.left.x", "p.left.x"),
    ] {
        let e = ugc_wdl_lang::parse_expr(text, Version::V1_1).unwrap();
        assert_eq!(e.to_string(), printed, "{text}");
    }
}

/// Operators are left-recursive, so a chain of them nests a tree for each
/// (while the parser's own stack stays short).
#[test]
fn long_chains_of_operators() {
    // (on a stack as large as the one ugc-wdl runs with)
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| {
            let chain = |op: &str, n: usize| {
                format!(
                    "version 1.1\nworkflow w {{\n  Int x = {}1\n}}\n",
                    format!("1 {op} ").repeat(n)
                )
            };
            parse(&chain("+", 9_000));
            for (op, n) in [("+", 11_000), ("*", 2_000_000), ("&&", 50_000)] {
                let (kind, _, message) = error(&chain(op, n));
                assert_eq!(kind, ErrorKind::Syntax);
                assert_eq!(message, "document is nested too deeply");
            }
            // and indexing and member access
            let (kind, _, message) = error(&format!(
                "version 1.1\nworkflow w {{\n  Int x = a{}\n}}\n",
                "[0]".repeat(20_000)
            ));
            assert_eq!(
                (kind, message.as_str()),
                (ErrorKind::Syntax, "document is nested too deeply")
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
