//! Records the git commit gpuq was built from, so `gpuq --version` and the
//! daemon's start line say exactly what is running: that of the checkout, or the one
//! git and GitHub write into a source archive. Other builds report the plain version.

use std::path::Path;
use std::process::Command;

/// `git archive` replaces the placeholder in this file with the commit (.gitattributes).
const ARCHIVED: &str = "packaging/commit.txt";

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// Whether the sources are a checkout of their own. Unpacked inside another repository, such as
/// the clone an AUR package is built in, git would answer with that repository's commit.
fn own_checkout() -> bool {
    let top =
        git(&["rev-parse", "--show-toplevel"]).and_then(|t| Path::new(&t).canonicalize().ok());
    top.is_some() && top == Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize().ok()
}

fn checkout_commit() -> Option<String> {
    let hash = git(&["rev-parse", "--short=10", "HEAD"])?;
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"]).is_some();
    Some(if dirty { format!("{hash}-dirty") } else { hash })
}

fn archived_commit() -> Option<String> {
    let text = std::fs::read_to_string(ARCHIVED).ok()?;
    let hash = text.trim();
    (hash.len() >= 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash[..10].to_owned())
}

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    let own = own_checkout();
    let commit = std::env::var("GPUQ_GIT_COMMIT").ok().or_else(|| {
        if own {
            checkout_commit()
        } else {
            archived_commit()
        }
    });
    let full = match commit {
        Some(c) => format!("{version} ({c})"),
        None => version.to_owned(),
    };
    println!("cargo:rustc-env=GPUQ_VERSION={full}");
    println!("cargo:rerun-if-env-changed=GPUQ_GIT_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");
    if Path::new(ARCHIVED).exists() {
        println!("cargo:rerun-if-changed={ARCHIVED}");
    }
    if !own {
        return;
    }
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        let dir = Path::new(&dir);
        for f in ["HEAD", "index", "packed-refs"] {
            println!("cargo:rerun-if-changed={}", dir.join(f).display());
        }
        if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"]) {
            println!("cargo:rerun-if-changed={}", dir.join(r).display());
        }
    }
}
