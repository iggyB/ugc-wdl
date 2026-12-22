//! `ugc-wdl --version`: the version, and the commit of a build from the
//! repository.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

#[test]
fn version_names_the_commit() {
    let out = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let said = String::from_utf8(out.stdout).unwrap();
    let said = said
        .strip_suffix('\n')
        .unwrap_or_else(|| panic!("{said:?}"));
    let plain = format!("ugc-wdl {}", env!("CARGO_PKG_VERSION"));
    // (as the build script decides: only where this package is the
    // repository's own)
    let commit = git(&["ls-files", "--error-unmatch", "Cargo.toml"])
        .and_then(|_| git(&["rev-parse", "--short=7", "HEAD"]));
    match commit {
        Some(commit) => assert_eq!(said, format!("{plain} ({commit})")),
        None => assert_eq!(said, plain),
    }
}
