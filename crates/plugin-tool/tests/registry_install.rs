//! `install ID[@VERSION]` and `update [ID]` through the registry client
//! (plugins spec 9.6, 10.2), end to end through the tool binary against a
//! local-directory (`file://`) registry this test builds and signs with a
//! throwaway key. No network: the only "registry" is a directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crabitty_plugin_package::sign::SecretKey;
use sha2::Digest as _;

fn bin() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target dir")
        .join(format!(
            "{}{}",
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
            std::env::consts::EXE_SUFFIX
        ))
}

struct Env {
    root: PathBuf,
}

impl Env {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "plugin-tool-reginstall-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        for d in [
            "config", "state", "cache", "home", "data", "sys", "local", "registry",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(bin());
        c.args(args)
            .env_clear()
            .env(
                format!("{}_CONFIG", crabitty_brand::ENV_PREFIX),
                self.root.join("config/config.toml"),
            )
            .env("HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CONFIG_DIRS", self.root.join("sys"))
            .env("LOCALAPPDATA", self.root.join("local"))
            .env("PROGRAMDATA", self.root.join("sys"))
            .env("APPDATA", self.root.join("config"));
        if let Some(v) = std::env::var_os("SYSTEMROOT") {
            c.env("SYSTEMROOT", v);
        }
        c.output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.success(),
            "{args:?}:\n{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn fails(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(!o.status.success(), "{args:?} should fail");
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = crabitty_plugin_package::fsutil::remove_tree(&self.root);
    }
}

fn file_url(p: &Path) -> String {
    let s = p.display().to_string().replace('\\', "/");
    if cfg!(windows) {
        format!("file:///{s}")
    } else {
        format!("file://{s}")
    }
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Packs the SDK template at `version` (its manifest's version replaced).
fn pack(env: &Env, version: &str) -> Vec<u8> {
    let src = env.root.join(format!("src-{version}"));
    std::fs::create_dir_all(&src).unwrap();
    let manifest = std::fs::read_to_string(repo().join("sdk/rust/template/plugin.toml"))
        .unwrap()
        .replace("version = \"0.1.0\"", &format!("version = \"{version}\""));
    std::fs::write(src.join("plugin.toml"), manifest).unwrap();
    std::fs::copy(
        repo().join("crates/plugin-testkit/fixtures/hello.wasm"),
        src.join("hello_plugin.wasm"),
    )
    .unwrap();
    let out = env.root.join(format!("hello-{version}.pkg"));
    env.ok(&[
        "pack",
        &src.display().to_string(),
        &out.display().to_string(),
    ]);
    std::fs::read(out).unwrap()
}

/// Writes the registry: the archives (relative URLs below the base) and a
/// signed index at `serial`.
fn publish(env: &Env, key: &SecretKey, serial: u64, versions: &[(&str, &[u8])]) {
    let ext = crabitty_brand::PLUGIN_PACKAGE_EXTENSION;
    let reg = env.root.join("registry");
    std::fs::create_dir_all(reg.join("v1")).unwrap();
    std::fs::create_dir_all(reg.join("archives")).unwrap();
    let mut releases = Vec::new();
    for (v, archive) in versions {
        let sha = crabitty_plugin_package::hex(&sha2::Sha256::digest(archive));
        std::fs::write(reg.join(format!("archives/{sha}.{ext}")), archive).unwrap();
        releases.push(serde_json::json!({
            "version": v,
            "api": "1.0.0-draft.1",
            "kind": "component",
            "capabilities": ["ui.notify"],
            "url": format!("archives/{sha}.{ext}"),
            "size": archive.len(),
            "sha256": sha,
        }));
    }
    let index = serde_json::json!({
        "format": 1,
        "serial": serial,
        "generated": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        "plugins": [{
            "id": "dev.example.hello",
            "name": "Hello",
            "releases": releases,
        }],
    });
    let bytes = serde_json::to_vec(&index).unwrap();
    let sig = key
        .sign(
            &bytes,
            &crabitty_plugin_registry::index::trusted_comment(serial),
            "test registry",
        )
        .unwrap();
    std::fs::write(reg.join("v1/index.json"), &bytes).unwrap();
    std::fs::write(reg.join("v1/index.json.minisig"), sig).unwrap();
}

#[test]
fn install_by_id_and_update_through_the_registry() {
    let env = Env::new();
    let key = SecretKey::from_seed(*b"THROWAWAY-TOOL-REGISTRY-KEY-0001", *b"TOOLREG1");
    let url = file_url(&env.root.join("registry"));
    std::fs::write(
        env.root.join("config/config.toml"),
        format!("[plugins]\nregistry_url = \"{url}\"\n"),
    )
    .unwrap();
    let v1 = pack(&env, "0.1.0");
    publish(&env, &key, 1, &[("0.1.0", &v1)]);

    // Without a pinned key: refused, nothing installed.
    let err = env.fails(&["install", "dev.example.hello", "--yes"]);
    assert!(err.contains("key"), "{err}");
    env.ok(&["registry", "key", &key.public_key()]);
    // An unknown version is refused.
    let err = env.fails(&["install", "dev.example.hello@9.9.9", "--yes"]);
    assert!(err.contains("no such release"), "{err}");
    // Non-interactive without --yes: refused (same consent as a file).
    env.fails(&["install", "dev.example.hello"]);
    let out = env.ok(&["install", "dev.example.hello", "--yes"]);
    assert!(out.contains("installed dev.example.hello 0.1.0"), "{out}");
    assert!(out.contains("trust: unsigned"), "{out}");
    let info = env.ok(&["info", "dev.example.hello", "--json"]);
    assert!(info.contains("0.1.0"), "{info}");
    assert!(
        env.ok(&["install", "dev.example.hello", "--yes"])
            .contains("nothing to do")
    );

    // A newer release: `update` installs it.
    let v2 = pack(&env, "0.2.0");
    publish(&env, &key, 2, &[("0.1.0", &v1), ("0.2.0", &v2)]);
    let out = env.ok(&["update", "--yes"]);
    assert!(
        out.contains("updating dev.example.hello 0.1.0 -> 0.2.0"),
        "{out}"
    );
    assert!(out.contains("installed dev.example.hello 0.2.0"), "{out}");
    assert!(env.ok(&["update", "--yes"]).contains("all up to date"));
    // An explicit older version is a downgrade: refused without the flag.
    let err = env.fails(&["install", "dev.example.hello@0.1.0", "--yes"]);
    assert!(err.contains("--allow-downgrade"), "{err}");

    // A tampered archive (hash no longer the signed index's) is refused.
    let sha = crabitty_plugin_package::hex(&sha2::Sha256::digest(&v1));
    let ext = crabitty_brand::PLUGIN_PACKAGE_EXTENSION;
    let mut bad = v1.clone();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    std::fs::write(env.root.join(format!("registry/archives/{sha}.{ext}")), bad).unwrap();
    // The archive cache would serve the good copy: clear it (under
    // XDG_CACHE_HOME on Unix, %LOCALAPPDATA%\<dir>\cache on Windows).
    let _ = std::fs::remove_dir_all(env.root.join("cache"));
    let _ = std::fs::remove_dir_all(
        env.root
            .join("local")
            .join(crabitty_brand::DIR_NAME)
            .join("cache"),
    );
    let err = env.fails(&[
        "install",
        "dev.example.hello@0.1.0",
        "--yes",
        "--allow-downgrade",
    ]);
    assert!(err.contains("does not match the index"), "{err}");
}
