//! Tells the build which commit it is made at, for `ugc-wdl --version`:
//! two builds of the same version are otherwise the same to look at.

use std::path::Path;
use std::process::Command;

/// What a `git` command prints, if it succeeds and prints anything.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    // Only where this package is a file of the repository it is in: a source
    // archive unpacked inside some other repository isn't at that one's commit.
    let commit = git(&["ls-files", "--error-unmatch", "Cargo.toml"])
        .and_then(|_| git(&["rev-parse", "--short=7", "HEAD"]));
    match &commit {
        Some(commit) => println!("cargo:rustc-env=UGC_WDL_VERSION={version} ({commit})"),
        None => println!("cargo:rustc-env=UGC_WDL_VERSION={version}"),
    }
    // Again when HEAD moves: its log grows with every commit, checkout and
    // merge (HEAD itself only names the branch).
    if commit.is_some()
        && let Some(dir) = git(&["rev-parse", "--absolute-git-dir"])
    {
        for file in ["HEAD", "logs/HEAD"] {
            let path = Path::new(&dir).join(file);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}
