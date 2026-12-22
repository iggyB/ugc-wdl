//! Loading and type checking, with results checked against miniwdl 1.15.0 (the
//! same documents give the same errors, positions and interfaces there).

use std::path::{Path, PathBuf};

use ugc_wdl_lang::typed::Document;
use ugc_wdl_lang::{ErrorKind, LoadError, LoadOptions, load};

const LIB: &str = r#"version 1.1

struct Sample {
  String name
  Array[File] reads
}

task count {
  input {
    Sample s
    Int min = 1
    String? label
  }
  command <<<
    echo ~{length(s.reads)}
  >>>
  output {
    Int n = length(s.reads)
    Sample same = s
  }
}

workflow per_sample {
  input {
    Sample s
  }
  call count { input: s }
  output {
    Int n = count.n
  }
}
"#;

const MAIN: &str = r#"version 1.1

import "lib.wdl" as lib alias Sample as Specimen

workflow main {
  input {
    Array[Specimen] samples
    Boolean deep = false
  }
  scatter (s in samples) {
    call lib.count { input: s, label = s.name }
    if (deep) {
      call lib.per_sample { input: s }
    }
  }
  output {
    Array[Int] counts = count.n
    Array[Int?] deep_counts = per_sample.n
  }
}
"#;

const ERRORS: &str = r#"version 1.0

task a {
  input {
    Int? maybe
    Float f = 1.5
  }
  Int i = maybe
  Int j = f
  command {
    echo ~{nope}
  }
  output {
    String s = stdout()
  }
}

task b {
  command {}
  output {
    Array[Int] xs = [1, "two"]
    Int n = length(1)
    Pair[Int,Int] p = (1, 2)
    Int m = p.third
  }
}
"#;

const CYCLE: &str = r#"version 1.0

workflow cycle {
  Int a = b + 1
  Int b = a
  call t
}

task t {
  input {
    Int x
  }
  command {}
}
"#;

const UNCALLABLE: &str = r#"version 1.0

import "incomplete.wdl" as inc

workflow outer {
  call inc.incomplete
}
"#;

const INCOMPLETE: &str = r#"version 1.0

task needs {
  input {
    Int x
  }
  command {}
}

workflow incomplete {
  call needs
  output {
  }
}
"#;

const STRUCTS: &str = r#"version 1.0

import "lib10.wdl" alias Sample as S2

struct Node {
  Node next
}
"#;

const LIB_1_0: &str = r#"version 1.0

struct Sample {
  String name
}
"#;

const COLLIDE: &str = r#"version 1.0

import "lib10.wdl"

struct Sample {
  Int id
}
"#;

/// Write the files to a fresh directory, returning its path.
fn setup(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ugc-wdl-lang-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, text) in files {
        std::fs::write(dir.join(file), text).unwrap();
    }
    dir
}

fn load_in(dir: &Path, file: &str) -> Result<std::rc::Rc<Document>, LoadError> {
    load(dir.join(file).to_str().unwrap(), &LoadOptions::default())
}

/// `(kind, "line:column", message)` of each error in an invalid document.
fn errors(e: LoadError) -> Vec<(ErrorKind, String, String)> {
    let LoadError::Invalid(inv) = e else {
        panic!("expected an invalid document, got {e:?}");
    };
    inv.errors
        .into_iter()
        .map(|e| {
            (
                e.kind,
                format!("{}:{}", e.pos.line, e.pos.column),
                e.message,
            )
        })
        .collect()
}

fn one_error(dir: &Path, file: &str) -> (ErrorKind, String, String) {
    let mut errors = errors(load_in(dir, file).expect_err(file));
    assert_eq!(errors.len(), 1, "{errors:?}");
    errors.remove(0)
}

#[test]
fn interfaces_across_imports() {
    let dir = setup("interfaces", &[("lib.wdl", LIB), ("main.wdl", MAIN)]);
    let doc = load_in(&dir, "main.wdl").unwrap();
    let wf = doc.workflow.as_ref().unwrap();
    let names = |v: &[(String, ugc_wdl_lang::typed::InputDecl)]| {
        v.iter()
            .map(|(n, d)| format!("{n}:{}", d.ty))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&wf.interface.available_inputs),
        [
            "samples:Array[Specimen]",
            "deep:Boolean",
            "count.min:Int",
            "count._runtime:Any",
            "per_sample.count.min:Int",
            "per_sample.count.label:String?",
            "per_sample.count._runtime:Any",
        ]
    );
    assert_eq!(
        names(&wf.interface.required_inputs),
        ["samples:Array[Specimen]"]
    );
    let outputs: Vec<String> = wf
        .interface
        .outputs
        .iter()
        .map(|(n, t)| format!("{n}:{t}"))
        .collect();
    assert_eq!(outputs, ["counts:Array[Int]", "deep_counts:Array[Int?]"]);
    assert!(wf.complete_calls);
    assert_eq!(doc.imports[0].namespace, "lib");
    assert_eq!(doc.struct_typedefs[0].name, "Specimen");
}

#[test]
fn errors_are_collected_in_order() {
    let dir = setup("collected", &[("errors.wdl", ERRORS)]);
    let e = errors(load_in(&dir, "errors.wdl").unwrap_err());
    let expected = [
        (
            ErrorKind::StaticTypeMismatch,
            "8:11",
            "Expected Int instead of Int? -- to coerce T? X into T, try select_first([X,defaultValue]) \
             or select_first([X]) (which might fail at runtime); to coerce Array[T?] X into Array[T], \
             try select_all(X)",
        ),
        (
            ErrorKind::StaticTypeMismatch,
            "9:11",
            "Expected Int instead of Float; perhaps try floor() or round()",
        ),
        (
            ErrorKind::UnknownIdentifier,
            "11:12",
            "Unknown identifier nope",
        ),
        (
            ErrorKind::StaticTypeMismatch,
            "22:20",
            "Expected Array[Any] instead of Int; length() requires Array, Map, Object, or String",
        ),
        (ErrorKind::NoSuchMember, "24:13", "No such member 'third'"),
    ];
    let e: Vec<_> = e
        .iter()
        .map(|(k, p, m)| (*k, p.as_str(), m.as_str()))
        .collect();
    assert_eq!(e, expected);
}

#[test]
fn workflow_checks() {
    let dir = setup(
        "workflows",
        &[
            ("cycle.wdl", CYCLE),
            ("uncallable.wdl", UNCALLABLE),
            ("incomplete.wdl", INCOMPLETE),
        ],
    );
    assert_eq!(
        one_error(&dir, "cycle.wdl"),
        (
            ErrorKind::CircularDependencies,
            "4:3".into(),
            "circular dependencies".into()
        )
    );
    let doc = load_in(&dir, "incomplete.wdl").unwrap();
    let wf = doc.workflow.as_ref().unwrap();
    assert!(!wf.complete_calls);
    assert_eq!(wf.interface.required_inputs[0].0, "needs.x");
    assert_eq!(
        one_error(&dir, "uncallable.wdl"),
        (
            ErrorKind::UncallableWorkflow,
            "6:3".into(),
            "Cannot call subworkflow inc.incomplete because its own calls have missing required \
             inputs, and/or it lacks an output section"
                .into()
        )
    );
}

#[test]
fn struct_checks() {
    let dir = setup(
        "structs",
        &[
            ("structs.wdl", STRUCTS),
            ("lib10.wdl", LIB_1_0),
            ("collide.wdl", COLLIDE),
        ],
    );
    assert_eq!(
        one_error(&dir, "structs.wdl"),
        (
            ErrorKind::CircularDependencies,
            "5:1".into(),
            "circular dependencies".into()
        )
    );
    assert_eq!(
        one_error(&dir, "collide.wdl"),
        (
            ErrorKind::MultipleDefinitions,
            "3:1".into(),
            "imported struct Sample must be aliased because it collides with a struct type in \
             this document"
                .into()
        )
    );
}

#[test]
fn import_failures() {
    let dir = setup(
        "imports",
        &[
            ("missing.wdl", "version 1.0\nimport \"nope.wdl\"\n"),
            ("circ.wdl", "version 1.0\nimport \"circ.wdl\"\n"),
        ],
    );
    let LoadError::Import(imp) = load_in(&dir, "missing.wdl").unwrap_err() else {
        panic!("expected an import failure");
    };
    assert_eq!(imp.message(), "Failed to import nope.wdl");
    assert!(matches!(imp.cause, Some(LoadError::NotFound(ref uri)) if uri == "nope.wdl"));

    // miniwdl gives up after 10 levels
    let mut e = load_in(&dir, "circ.wdl").unwrap_err();
    let mut depth = 0;
    while let LoadError::Import(imp) = e {
        depth += 1;
        match imp.cause {
            Some(cause) => e = cause,
            None => {
                assert_eq!(
                    imp.message(),
                    "Failed to import circ.wdl, exceeded import_max_depth; circular imports?"
                );
                break;
            }
        }
    }
    assert_eq!(depth, 10);

    assert!(matches!(
        load("no/such/file.wdl", &LoadOptions::default()),
        Err(LoadError::NotFound(uri)) if uri == "no/such/file.wdl"
    ));
}
