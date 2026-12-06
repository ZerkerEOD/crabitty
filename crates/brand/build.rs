//! Exports the build id (`BRAND_BUILD_ID`, read by `BUILD_ID`): the value of
//! `CRABITTY_BUILD_ID` when it is set (distribution builds, which have no
//! repository, set it to their own id), else the commit of the source tree
//! (`git rev-parse --short=12 HEAD`, with `-dirty` when tracked files were
//! changed), else `unknown`. Never a network call, and never a failure of
//! the build: whatever git does, an id comes out.
//!
//! Also exports the build's time (`BRAND_BUILD_TIME`, seconds since 1970,
//! read by `BUILD_TIME`): the value of `CRABITTY_BUILD_TIME` when it is a
//! number, else the time of the source tree's commit (the time of this
//! build when tracked files were changed), else `0`; and the stamp two
//! builds are compared by (`BRAND_VERSION_TEXT`, read by `VERSION_TEXT`).

use std::path::Path;
use std::process::Command;

/// The variable a distribution sets.
const VAR: &str = "CRABITTY_BUILD_ID";
/// The longest id kept; a longer value is cut.
const MAX: usize = 64;
/// The variable a distribution sets for the build's time.
const TIME_VAR: &str = "CRABITTY_BUILD_TIME";
/// The most of the id that the stamp carries (the stamp travels in a
/// field of at most 64 bytes).
const STAMP_ID: usize = 32;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()
        .map(|s| s.trim().to_owned())
}

/// The id: printable ASCII without spaces only, at most [`MAX`] bytes.
fn clean(v: &str) -> String {
    v.chars()
        .filter(|c| c.is_ascii_graphic())
        .take(MAX)
        .collect()
}

fn main() {
    println!("cargo:rerun-if-env-changed={VAR}");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let id = match std::env::var(VAR) {
        Ok(v) if !clean(&v).is_empty() => clean(&v),
        _ => {
            // Rebuilt when the commit or the index changes (a checkout, a
            // commit, a staged edit).
            for which in ["HEAD", "index"] {
                if let Some(p) = git(dir, &["rev-parse", "--git-path", which]) {
                    let p = Path::new(&p);
                    let p = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        dir.join(p)
                    };
                    if p.exists() {
                        println!("cargo:rerun-if-changed={}", p.display());
                    }
                }
            }
            match git(dir, &["rev-parse", "--short=12", "HEAD"]) {
                Some(head) if !clean(&head).is_empty() => {
                    let dirty = git(dir, &["status", "--porcelain", "--untracked-files=no"])
                        .is_some_and(|s| !s.is_empty());
                    let mut id = clean(&head);
                    if dirty {
                        id.push_str("-dirty");
                    }
                    id
                }
                _ => "unknown".to_owned(),
            }
        }
    };
    println!("cargo:rustc-env=BRAND_BUILD_ID={id}");

    println!("cargo:rerun-if-env-changed={TIME_VAR}");
    let digits = |v: &str| {
        let v = v.trim();
        (!v.is_empty() && v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit()))
            .then(|| v.to_owned())
    };
    let time = std::env::var(TIME_VAR)
        .ok()
        .and_then(|v| digits(&v))
        .or_else(|| {
            if id.ends_with("-dirty") {
                // Changed files have no commit time: this build's own.
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs().to_string())
            } else {
                git(dir, &["log", "-1", "--format=%ct"]).and_then(|v| digits(&v))
            }
        })
        .unwrap_or_else(|| "0".to_owned());
    println!("cargo:rustc-env=BRAND_BUILD_TIME={time}");
    let short: String = id.chars().take(STAMP_ID).collect();
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());
    println!("cargo:rustc-env=BRAND_VERSION_TEXT={version}+{short}.{time}");
}
