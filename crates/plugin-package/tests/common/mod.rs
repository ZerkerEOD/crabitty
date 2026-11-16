//! Shared test helpers: a throwaway store in a temporary directory,
//! package building and test-only signing keys (fixed seeds, never written
//! outside the temporary directory).

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use hermitty_plugin_package::archive::{PackEntry, pack};
use hermitty_plugin_package::installer::FsInstaller;
use hermitty_plugin_package::sign::SecretKey;
use hermitty_plugin_package::store::Layout;

/// A temporary directory removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "hpkg-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = hermitty_plugin_package::fsutil::remove_tree(&self.0);
    }
}

/// A layout entirely inside `root`.
pub fn layout(root: &Path) -> Layout {
    Layout {
        data: root.join("data"),
        state: root.join("state"),
        cache: root.join("cache"),
        config: root.join("config"),
        bundled: Some(root.join("bundled")),
    }
}

pub fn installer(root: &Path) -> FsInstaller {
    FsInstaller::open(layout(root)).unwrap()
}

/// A test-only key from a fixed seed.
pub fn key(seed: u8) -> SecretKey {
    SecretKey::from_seed([seed; 32], [seed; 8])
}

pub fn manifest(id: &str, version: &str, caps: &[&str]) -> String {
    let caps: Vec<String> = caps.iter().map(|c| format!("{c:?}")).collect();
    format!(
        r#"manifest = 1
id = "{id}"
name = "Test"
version = "{version}"
api = "1.0"
kind = "component"
capabilities = [{}]

[entry]
component = "plugin.wasm"
"#,
        caps.join(", ")
    )
}

/// A component package with `caps` and a component body that differs per
/// version.
pub fn package(id: &str, version: &str, caps: &[&str]) -> Vec<u8> {
    pack(&[
        PackEntry {
            path: "plugin.toml".into(),
            data: manifest(id, version, caps).into_bytes(),
            executable: false,
        },
        PackEntry {
            path: "plugin.wasm".into(),
            data: format!("\0asm component {id} {version}").into_bytes(),
            executable: false,
        },
        PackEntry {
            path: "assets/readme.txt".into(),
            data: b"hello".to_vec(),
            executable: false,
        },
    ])
    .unwrap()
}

pub fn signed(id: &str, version: &str, caps: &[&str], k: &SecretKey) -> (Vec<u8>, String) {
    let a = package(id, version, caps);
    let s = hermitty_plugin_package::sign::sign_package(&a, k).unwrap();
    (a, s)
}

/// Every file under `root`, relative, sorted (for "no partial state").
pub fn tree(root: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if e.file_type().unwrap().is_dir() {
                out.push(format!("{rel}/"));
                walk(base, &p, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}
