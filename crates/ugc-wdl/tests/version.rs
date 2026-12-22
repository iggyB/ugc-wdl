//! `ugc-wdl --version`: the version, and the commit of a build from the
//! repository; and what it says under the name `miniwdl`.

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

/// Run through a link named `miniwdl`, it gives miniwdl's version in
/// miniwdl's form, for what reads it from the line's start, and then its own.
/// Under any other name it says what it says as `ugc-wdl`.
#[test]
fn version_as_miniwdl() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("version-links");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let said = |name: &str, flag: &str| -> String {
        let link = dir.join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ugc-wdl"), &link).unwrap();
        }
        let out = Command::new(&link).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{name} {flag}");
        String::from_utf8(out.stdout).unwrap()
    };
    let own = said("wdl", "--version");
    assert!(
        own.starts_with(&format!("ugc-wdl {}", env!("CARGO_PKG_VERSION"))),
        "{own}"
    );

    let as_miniwdl = said("miniwdl", "--version");
    let rest = as_miniwdl
        .strip_prefix("miniwdl v1.15.0 (ugc-wdl ")
        .unwrap_or_else(|| panic!("{as_miniwdl:?}"));
    // (the same version and commit, without the brackets round the commit)
    let own = own.trim_end().strip_prefix("ugc-wdl ").unwrap();
    assert_eq!(rest, format!("{})\n", own.replace(['(', ')'], "")));
    assert_eq!(as_miniwdl.lines().count(), 1);
    assert_eq!(said("miniwdl", "-V"), as_miniwdl);
    // (the usage line has the name it was run under in any case)
    let help = said("miniwdl", "--help");
    assert!(help.contains("Usage: miniwdl "), "{help}");
}
