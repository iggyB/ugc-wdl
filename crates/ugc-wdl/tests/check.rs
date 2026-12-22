//! `ugc-wdl check` with lint warnings, compared with `miniwdl check` 1.15.0: each
//! expected output is what miniwdl prints for the same documents and flags.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch_dir(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in files {
        std::fs::write(dir.join(name), text).unwrap();
    }
    dir
}

/// Run `ugc-wdl check` in `dir`, where shellcheck isn't on the PATH.
fn check(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .env_clear()
        .current_dir(dir)
        .arg("check")
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

const LIB: &str = "version 1.1

struct Pt {
  Int x
  Map[Int,String] labels
}

task t {
  input {
    File in_bam
    File in_bai
    Int n
    Map[Int,String] m
    String? s = \"x\"
  }
  command <<<
\t  echo ~{n} ~{sep=\" \" [1,2]}
  >>>
  runtime {
    docker: 1
    cpu: \"2.5\"
    memory: \"4 XB\"
    bogus: true
  }
  output {
    File? out = \"out.txt\"
    Int k = n
  }
}
";

const MAIN: &str = "version 1.0

import \"lib.wdl\" as lib
import \"lib.wdl\" as unused

workflow main {
  input {
    Array[String] names
    Int? maybe
    File f = \"gs://bucket/x\"
    Pt p = read_json(\"x.json\")  # !UnverifiedStruct
  }
  Int lib = 1
  String s = 1 + \"a\"
  String s2 = maybe + \"x\"
  Array[String] mixed = [1, \"a\"]
  Array[File] fs = [\"a\"]
  Int y = z + 1
  Int z = 2
  scatter (t in names) {
    call lib.t as t2 { input: n = maybe, in_bam = t, m = {} }
  }
  call lib.t as t3 { input: n = 1, m = {1: \"a\"}, in_bam = \"x\" }
  Array[String] sel = select_all(names)
  Float sz = size(\"x\")
  output {
    Array[Int] ks = t2.k
  }
}
";

#[test]
fn outline_shows_lint_warnings() {
    let dir = scratch_dir("lint_outline", &[("lib.wdl", LIB), ("main.wdl", MAIN)]);
    let out = check(&dir, &["--no-shellcheck", "--no-quant-check", "main.wdl"]);
    assert_eq!(text(&out.stderr), "");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "main.wdl
    (Ln 3, Col 1) ImportNewerWDL, imported document has newer WDL version
    (Ln 4, Col 1) UnusedImport, no use of workflow, tasks, or structs defined in the imported document unused
    (Ln 4, Col 1) ImportNewerWDL, imported document has newer WDL version
    workflow main
        (Ln 10, Col 5) UnusedDeclaration, nothing references File f
        (Ln 10, Col 5) FileCoercion, File f = \"URI\" may work with miniwdl, but for WDL portability, provide default URI in inputs JSON file
        (Ln 11, Col 5) NonStringKeyMapJSON, input Pt p contains Map[Int,String]; Maps with non-String keys are not JSON-serializable per WDL spec (miniwdl may allow)
        (Ln 11, Col 5) UnusedDeclaration, nothing references Pt p
        (Ln 11, Col 22) FileCoercion, File argument of read_json() = :String:
        (Ln 13, Col 3) NameCollision, declaration of 'lib' collides with imported document namespace
        (Ln 13, Col 3) UnusedDeclaration, nothing references Int lib
        (Ln 14, Col 3) UnusedDeclaration, nothing references String s
        (Ln 15, Col 3) UnusedDeclaration, nothing references String s2
        (Ln 15, Col 15) OptionalCoercion, infix operator has :Int?: and :String: operands
        (Ln 16, Col 3) UnusedDeclaration, nothing references Array[String] mixed
        (Ln 16, Col 25) StringCoercion, Array[String]+ literal = [:Int:, :String:]
        (Ln 17, Col 3) UnusedDeclaration, nothing references Array[File] fs
        (Ln 17, Col 3) FileCoercion, Array[File] fs = :Array[String]+:
        (Ln 18, Col 3) UnusedDeclaration, nothing references Int y
        (Ln 18, Col 11) ForwardReference, reference to z precedes its declaration
        scatter t
            call lib.t as t2
                (Ln 21, Col 5) IncompleteCall, required input(s) omitted in call to t (in_bai)
                (Ln 21, Col 35) OptionalCoercion, input Int n = :Int?:
                (Ln 21, Col 51) FileCoercion, input File in_bam = :String:
                (Ln 21, Col 58) NonStringKeyMapJSON, input Map[Int,String] m contains Map[Int,String]; Maps with non-String keys are not JSON-serializable per WDL spec (miniwdl may allow)
        call lib.t as t3
            (Ln 23, Col 3) IncompleteCall, required input(s) omitted in call to t (in_bai)
            (Ln 23, Col 3) UnusedCall, nothing references the outputs of the call t3 nor are are they output from the workflow main
            (Ln 23, Col 40) NonStringKeyMapJSON, input Map[Int,String] m contains Map[Int,String]; Maps with non-String keys are not JSON-serializable per WDL spec (miniwdl may allow)
            (Ln 23, Col 59) FileCoercion, input File in_bam = :String:
        (Ln 24, Col 3) UnusedDeclaration, nothing references Array[String] sel
        (Ln 24, Col 34) SelectArray, array of non-optional items passed to select_all
        (Ln 25, Col 3) UnusedDeclaration, nothing references Float sz
        (Ln 25, Col 19) FileCoercion, File?/Array[File?] argument of size() = :String:
    lib : lib.wdl
        task t
            (Ln 17, Col 1) MixedIndentation, command indented with both spaces & tabs
            (Ln 17, Col 16) Deprecated, use sep()/select_first()/if-then-else expressions instead of sep/default/true/false placeholder options [WDL >= 1.1]
            (Ln 20, Col 13) UnexpectedRuntimeValue, expected String/Array for task runtime.docker
            (Ln 21, Col 10) UnexpectedRuntimeValue, expected Int for task runtime.cpu
            (Ln 22, Col 13) UnexpectedRuntimeValue, runtime.memory doesn't follow expected format like '8G' or '1024 MiB'
            (Ln 23, Col 12) UnknownRuntimeKey, unknown entry in task runtime section: bogus
            (Ln 10, Col 5) UnusedDeclaration, nothing references File in_bam
            (Ln 13, Col 5) NonStringKeyMapJSON, input Map[Int,String] m contains Map[Int,String]; Maps with non-String keys are not JSON-serializable per WDL spec (miniwdl may allow)
            (Ln 13, Col 5) UnusedDeclaration, nothing references Map[Int,String] m
            (Ln 14, Col 5) UnusedDeclaration, nothing references String? s
            (Ln 14, Col 5) UnnecessaryQuantifier, input String? s is implicitly optional since it has a default; consider removing ? quantifier, which may not behave consistently between WDL interpreters
    unused : lib.wdl
        task t (not called)
            (Ln 17, Col 1) MixedIndentation, command indented with both spaces & tabs
            (Ln 17, Col 16) Deprecated, use sep()/select_first()/if-then-else expressions instead of sep/default/true/false placeholder options [WDL >= 1.1]
            (Ln 20, Col 13) UnexpectedRuntimeValue, expected String/Array for task runtime.docker
            (Ln 21, Col 10) UnexpectedRuntimeValue, expected Int for task runtime.cpu
            (Ln 22, Col 13) UnexpectedRuntimeValue, runtime.memory doesn't follow expected format like '8G' or '1024 MiB'
            (Ln 23, Col 12) UnknownRuntimeKey, unknown entry in task runtime section: bogus
            (Ln 10, Col 5) UnusedDeclaration, nothing references File in_bam
            (Ln 13, Col 5) NonStringKeyMapJSON, input Map[Int,String] m contains Map[Int,String]; Maps with non-String keys are not JSON-serializable per WDL spec (miniwdl may allow)
            (Ln 13, Col 5) UnusedDeclaration, nothing references Map[Int,String] m
            (Ln 14, Col 5) UnusedDeclaration, nothing references String? s
            (Ln 14, Col 5) UnnecessaryQuantifier, input String? s is implicitly optional since it has a default; consider removing ? quantifier, which may not behave consistently between WDL interpreters
");
}

const SUPPRESSIONS: &str = "version 1.1

workflow w {
  input {
    Int a  # !UnusedDeclaration
    Int b
    # !UnusedDeclaration
    Int c
  }
  Int d = 1 + 2
}
";

#[test]
fn suppression_comments_and_flags() {
    let dir = scratch_dir("lint_suppress", &[("supp.wdl", SUPPRESSIONS)]);

    let out = check(&dir, &["--no-shellcheck", "supp.wdl"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        "supp.wdl\n    workflow w\n        \
         (Ln 8, Col 5) UnusedDeclaration, nothing references Int c\n        \
         (Ln 10, Col 3) UnusedDeclaration, nothing references Int d\n"
    );

    let out = check(&dir, &["--no-shellcheck", "--no-suppress", "supp.wdl"]);
    assert_eq!(
        text(&out.stdout),
        "supp.wdl\n    workflow w\n        \
         (Ln 5, Col 5) UnusedDeclaration (suppressed), nothing references Int a\n        \
         (Ln 6, Col 5) UnusedDeclaration (suppressed), nothing references Int b\n        \
         (Ln 8, Col 5) UnusedDeclaration, nothing references Int c\n        \
         (Ln 10, Col 3) UnusedDeclaration, nothing references Int d\n"
    );

    // --strict fails when warnings are shown
    let out = check(&dir, &["--no-shellcheck", "--strict", "supp.wdl"]);
    assert_eq!(out.status.code(), Some(2));
    let out = check(
        &dir,
        &[
            "--no-shellcheck",
            "--strict",
            "--suppress",
            "UnusedDeclaration",
            "supp.wdl",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "supp.wdl\n    workflow w\n");
}

#[test]
fn suggests_installing_shellcheck() {
    let dir = scratch_dir("lint_shellcheck", &[("supp.wdl", SUPPRESSIONS)]);
    let out = check(&dir, &["supp.wdl"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stderr),
        "* Suggestion: install shellcheck (www.shellcheck.net) to check task commands. \
         (--suppress CommandShellCheck suppresses this message)\n"
    );
    let out = check(&dir, &["--suppress", "CommandShellCheck", "supp.wdl"]);
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn fails_where_miniwdl_linter_fails() {
    // miniwdl's linter looks up the struct type of member `i` by the name it has
    // in the imported document, which this one aliased away
    let dir = scratch_dir(
        "lint_failure",
        &[
            (
                "lib.wdl",
                "version 1.0\nstruct Inner {\n  Int x\n}\nstruct Outer {\n  Inner i\n}\n",
            ),
            (
                "main.wdl",
                "version 1.0\nimport \"lib.wdl\" alias Inner as In2\nworkflow w {\n  input {\n    Outer o\n  }\n}\n",
            ),
        ],
    );
    let out = check(&dir, &["--no-shellcheck", "main.wdl"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stdout), "");
}

/// WDL 1.2: requirements and hints sections, env declarations, multi-line
/// strings, `task.*`, struct meta sections and the new functions.
const V1_2: &str = r#"version 1.2

struct Sample {
  String name
  File? reads

  meta {
    description: "one sample"
  }
  parameter_meta {
    name: "sample name"
  }
}

task greet {
  input {
    Sample sample
    env String greeting = "hello"
    String unused_env = "x"
  }
  String banner = <<<
    ~{greeting},
      ~{sample.name}!
  >>>
  command <<<
    echo "$greeting ~{task.name} attempt ~{task.attempt}"
    echo "~{banner}"
  >>>
  requirements {
    container: "ubuntu:22.04"
    cpu: 1
    max_retries: 2
    return_codes: [0, 1]
  }
  hints {
    short_task: true
  }
  output {
    String out = read_string(stdout())
    Int rc = task.return_code
    Boolean found = matches(out, "hello")
    String? word = find(out, "[a-z]+")
  }
}

task old_style {
  command <<< echo hi >>>
  runtime {
    docker: "ubuntu:22.04"
    returnCodes: 0
  }
}

workflow main {
  input {
    Array[Sample] samples
  }
  scatter (s in samples) {
    call greet { sample = s }
  }
  call old_style
  output {
    Array[Int] squares = [2 ** 2, 3 ** 2]
    Array[Array[String]] pairs = chunk(greet.out, 2)
    Boolean any_one = contains(greet.rc, 1)
    String joined = join_paths("/data", ["a", "b.txt"])
  }
}
"#;

#[test]
fn wdl_1_2_document() {
    let dir = scratch_dir("lint_v1_2", &[("v12.wdl", V1_2)]);
    let out = check(&dir, &["--suppress", "CommandShellCheck", "v12.wdl"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        "v12.wdl
    workflow main
        scatter s
            call greet
        call old_style
    task greet
        (Ln 19, Col 5) UnusedDeclaration, nothing references String unused_env
    task old_style
        (Ln 48, Col 3) Deprecated, use task requirements/hints sections instead of runtime section [WDL >= 1.2]
        (Ln 49, Col 13) Deprecated, use container instead of docker runtime/requirements attribute [WDL >= 1.2]
        (Ln 50, Col 18) Deprecated, use return_codes instead of returnCodes runtime/requirements attribute [WDL >= 1.2]
"
    );
}

/// A web server on 127.0.0.1 answering requests for the paths in `pages` with
/// their text, and others with 404 as Python's `http.server` does. Returns its URL.
fn serve(pages: &'static [(&'static str, &'static str)]) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let mut header = String::new();
            while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                header.clear();
            }
            let path = request.split(' ').nth(1).unwrap_or("");
            let response = match pages.iter().find(|(p, _)| *p == path) {
                Some((_, body)) => {
                    format!(
                        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                }
                None => "HTTP/1.0 404 File not found\r\nContent-Length: 0\r\n\r\n".to_string(),
            };
            let _ = stream.write_all(response.as_bytes());
        }
    });
    url
}

#[test]
fn documents_by_url() {
    let url = serve(&[
        (
            "/wf/main.wdl",
            "version 1.0\nimport \"sub/lib.wdl\" as lib\nworkflow main {\n  call lib.hello\n}\n",
        ),
        (
            "/wf/sub/lib.wdl",
            "version 1.0\ntask hello {\n  command {}\n}\n",
        ),
        (
            "/wf/broken.wdl",
            "version 1.0\nimport \"../gone.wdl\"\nworkflow broken {}\n",
        ),
    ]);
    // (the user's own options for curl aren't for these downloads: these
    // would put the headers in the document and hide the server's answer)
    let dir = scratch_dir("check_url", &[(".curlrc", "include\nfail\n")]);
    let run = |uri: &str| {
        Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
            .env("HOME", &dir)
            .current_dir(&dir)
            .args(["check", "--no-shellcheck", uri])
            .output()
            .unwrap()
    };
    // imports relative to the URL
    let out = run(&format!("{url}/wf/main.wdl"));
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "main.wdl
    workflow main
        call lib.hello
    lib : lib.wdl
        task hello
"
    );
    let out = run(&format!("{url}/wf/broken.wdl"));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        text(&out.stderr),
        format!(
            "({url}/wf/broken.wdl Ln 2 Col 1) Failed to import ../gone.wdl
HTTP Error 404: File not found
"
        )
    );
    // miniwdl fails with Python's exception (the end of its traceback)
    let out = run(&format!("{url}/wf/gone.wdl"));
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "HTTPError: HTTP Error 404: File not found\n"
    );
}

#[test]
fn check_inputs() {
    let wdl = "version 1.0
task t { input { File f  Int n } command {} }
workflow w { input { Array[File] files  Int n = 1 } scatter (f in files) { call t { input: f = f, n = n } } }
";
    let dir = scratch_dir(
        "check_inputs",
        &[
            ("w.wdl", wdl),
            ("a.txt", "a\n"),
            ("ok.json", r#"{"w.files": ["a.txt"]}"#),
            ("missing.json", r#"{"w.files": ["b.txt"]}"#),
            ("typo.json", r#"{"w.file": ["a.txt"]}"#),
            ("type.json", r#"{"w.files": ["a.txt"], "w.n": "x"}"#),
        ],
    );
    let ok = check(&dir, &["-i", "ok.json", "w.wdl"]);
    assert_eq!(ok.status.code(), Some(0), "{}", text(&ok.stderr));
    // the outline is the same as without --input
    assert_eq!(ok.stdout, check(&dir, &["w.wdl"]).stdout);
    for (file, message) in [
        ("missing.json", "File not found: b.txt"),
        ("typo.json", "unknown input/output: w.file"),
        ("type.json", "w.n"),
    ] {
        let out = check(&dir, &["--input", file, "w.wdl"]);
        assert_eq!(out.status.code(), Some(2), "{file}");
        assert!(
            text(&out.stderr).contains(message),
            "{file}: {}",
            text(&out.stderr)
        );
    }
    let out = check(&dir, &["-i", "{}", "w.wdl"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("missing required inputs for w: files"));
    // a task's inputs
    let out = check(&dir, &["-i", r#"{"f": "a.txt"}"#, "--task", "t", "w.wdl"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("missing required inputs for t: n"));
    let out = check(
        &dir,
        &["-i", r#"{"f": "a.txt", "n": 2}"#, "--task", "t", "w.wdl"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
}
