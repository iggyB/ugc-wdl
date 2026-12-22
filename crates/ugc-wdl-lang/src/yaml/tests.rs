//! Cases checked against ruamel.yaml 0.19.1 (the comparison that is made
//! before a release has many more).

use super::*;

/// The `repr()` of what the document loads as, or the error.
fn load_repr(text: &str) -> String {
    let text = text.to_string();
    // with a stack for deep nesting, as ugc-wdl's
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || match load(&text) {
            Ok(y) => y.repr(y.root()),
            Err(e) => e.to_string(),
        })
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn json() {
    assert_eq!(
        load_repr(r#"{"a": 1, "b": [true, null, 1.5, "x"]}"#),
        "{'a': 1, 'b': [True, None, 1.5, 'x']}"
    );
    assert_eq!(load_repr(""), "None");
    assert_eq!(load_repr("# only a comment\n"), "None");
}

#[test]
fn implicit_types() {
    assert_eq!(
        load_repr("a: 0o17\nb: 0x1F\nc: 1_000\nd: .inf\ne: yes\nf: ~\ng:"),
        "{'a': 15, 'b': 31, 'c': 1000, 'd': inf, 'e': 'yes', 'f': None, 'g': None}"
    );
    // YAML 1.1's octals, booleans and sexagesimals
    assert_eq!(
        load_repr("%YAML 1.1\n---\na: 017\nb: yes\nc: 1:20"),
        "{'a': 15, 'b': True, 'c': 80}"
    );
    assert_eq!(
        load_repr("a: 2001-12-14t21:59:43.10-05:00\nb: 2001-12-14"),
        "{'a': datetime.datetime(2001, 12, 14, 21, 59, 43, 100000, \
         tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=68400), '-05:00')), \
         'b': datetime.date(2001, 12, 14)}"
    );
    assert_eq!(
        load_repr("a: 123456789012345678901234567890"),
        "{'a': 123456789012345678901234567890}"
    );
}

#[test]
fn tags() {
    assert_eq!(
        load_repr("a: !!binary aGk=\nb: !!set {x}\nc: !!omap [x: 1]\nd: !!pairs [x: 1]"),
        "{'a': b'hi', 'b': {'x'}, 'c': ordereddict([('x', 1)]), 'd': [('x', 1)]}"
    );
    assert_eq!(
        load_repr("a: !local x"),
        "ConstructorError: could not determine a constructor for the tag '!local'\n  \
         in \"<unicode string>\", line 1, column 4:\n    a: !local x\n       ^ (line: 1)"
    );
}

#[test]
fn aliases_and_merges() {
    assert_eq!(
        load_repr("a: &x [1]\nb: *x\nc: {<<: {d: 1}, e: 2}"),
        "{'a': [1], 'b': [1], 'c': {'d': 1, 'e': 2}}"
    );
    // an alias is the same object, so a list may contain itself
    assert_eq!(load_repr("a: &a [*a]"), "{'a': [[...]]}");
    let y = load("a: &x [1]\nb: *x").unwrap();
    let Data::Dict(items) = y.get(y.root()) else {
        panic!()
    };
    assert_eq!(items[0].1, items[1].1);
}

#[test]
fn keys() {
    assert_eq!(load_repr("? [a, b]\n: 1"), "{('a', 'b'): 1}");
    assert_eq!(
        load_repr("{1: a, 1.0: b}"),
        "DuplicateKeyError: while constructing a mapping\n  \
         in \"<unicode string>\", line 1, column 1:\n    {1: a, 1.0: b}\n    ^ (line: 1)\n\
         found duplicate key \"1.0\" with value \"b\" (original value: \"a\")\n  \
         in \"<unicode string>\", line 1, column 8:\n    {1: a, 1.0: b}\n           ^ (line: 1)\n\
         \nTo suppress this check see:\n    https://yaml.dev/doc/ruamel.yaml/api/#Duplicate_keys\n"
    );
    // .nan is one object (so equal to itself as a key)
    assert!(load_repr("{.nan: 1, .nan: 2}").starts_with("DuplicateKeyError"));
    assert_eq!(
        load_repr("{!!float nan: 1, !!float nan: 2}"),
        "{nan: 1, nan: 2}"
    );
    assert!(load_repr("? {a: 1}\n: 2").contains("found unhashable key"));
    assert_eq!(
        load_repr("? [[a]]\n: 1"),
        "TypeError: unhashable type: 'list'"
    );
}

#[test]
fn construction_order() {
    // as ruamel.yaml, collections are filled in after their mapping is: the
    // duplicate key is found before the !!seq that isn't a sequence
    assert!(
        load_repr("a: !!seq {b: c}\na: 1")
            .contains("found duplicate key \"a\" with value \"1\" (original value: \"[]\")")
    );
}

#[test]
fn errors() {
    assert_eq!(
        load_repr("a: [b"),
        "ParserError: while parsing a flow sequence\n  \
         in \"<unicode string>\", line 1, column 4:\n    a: [b\n       ^ (line: 1)\n\
         expected ',' or ']', but got '<stream end>'\n  \
         in \"<unicode string>\", line 1, column 6:\n    a: [b\n         ^ (line: 1)"
    );
    assert_eq!(
        load_repr("a: b: c"),
        "ScannerError: mapping values are not allowed here\n  \
         in \"<unicode string>\", line 1, column 5:\n    a: b: c\n        ^ (line: 1)"
    );
    assert!(
        load_repr("- a\n- b\n--- c")
            .starts_with("ComposerError: expected a single document in the stream")
    );
    assert_eq!(
        load_repr("a: \x07"),
        "ReaderError: unacceptable character #x0007: special characters are not allowed\n  \
         in \"<unicode string>\", position 3"
    );
    // nesting too deep for the stack
    let deep = "[".repeat(20_000) + &"]".repeat(20_000);
    assert!(load_repr(&deep).starts_with("RecursionError"));
}

#[test]
fn deepest() {
    let deep = |n: usize| "[".repeat(n) + &"]".repeat(n);
    assert!(load_repr(&deep(10_000)).starts_with("[[[["));
    assert!(load_repr(&deep(10_001)).starts_with("RecursionError"));
    let keys = |n: usize| "? ".to_string() + &deep(n) + "\n: 1";
    // (constructed, and then unhashable)
    assert_eq!(
        load_repr(&keys(9_999)),
        "TypeError: unhashable type: 'list'"
    );
}
