//! The registry subcommands end to end (plugins spec 9.6 and 10.1): the
//! tool binary with an isolated configuration, state and cache, against a
//! local-directory (`file://`) registry built from the registry crate's
//! golden fixtures. No network: the only "registry" is a directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The tool binary: Cargo builds a package's binaries before its
/// integration tests, next to the `deps` directory holding this test.
fn bin() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target dir")
        .join(format!(
            "{}{}",
            hermitty_brand::PLUGIN_TOOL_BINARY_NAME,
            std::env::consts::EXE_SUFFIX
        ))
}

struct Env {
    root: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "plugin-tool-registry-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        for d in ["config", "state", "cache", "home", "sys", "local"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { root }
    }

    fn config(&self, text: &str) {
        std::fs::write(self.root.join("config/config.toml"), text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(bin());
        c.args(args)
            .env_clear()
            .env(
                format!("{}_CONFIG", hermitty_brand::ENV_PREFIX),
                self.root.join("config/config.toml"),
            )
            .env("HOME", self.root.join("home"))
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
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-registry/tests/fixtures/index")
}

fn file_url(p: &Path) -> String {
    let s = p.display().to_string().replace('\\', "/");
    if cfg!(windows) {
        format!("file:///{s}")
    } else {
        format!("file://{s}")
    }
}

/// A local-directory registry serving the golden `good` index.
fn registry(env: &Env) -> (String, String) {
    let reg = env.root.join("registry/v1");
    std::fs::create_dir_all(&reg).unwrap();
    std::fs::copy(fixtures().join("good.index.json"), reg.join("index.json")).unwrap();
    std::fs::copy(
        fixtures().join("good.index.json.minisig"),
        reg.join("index.json.minisig"),
    )
    .unwrap();
    let pubfile = std::fs::read_to_string(fixtures().join("THROWAWAY-TEST-KEY.pub")).unwrap();
    let key = pubfile.lines().nth(1).unwrap().to_owned();
    (file_url(&env.root.join("registry")), key)
}

#[test]
fn nothing_happens_without_a_configured_registry() {
    let env = Env::new("none");
    env.config("");
    let (out, _) = text(&env.run(&["registry"]));
    assert!(out.contains("no plugin registry is configured"), "{out}");
    for args in [
        &["search", "x"][..],
        &["outdated"][..],
        &["search", "--offline"][..],
    ] {
        let o = env.run(args);
        let (out, err) = text(&o);
        // `outdated` with nothing installed has nothing to check.
        if args[0] == "outdated" {
            assert!(o.status.success(), "{out}{err}");
            continue;
        }
        assert_eq!(o.status.code(), Some(1), "{args:?}: {out}{err}");
        assert!(err.contains("no plugin registry is configured"), "{err}");
    }
    assert!(
        std::fs::read_dir(env.root.join("cache"))
            .unwrap()
            .next()
            .is_none(),
        "nothing may be cached"
    );
}

#[test]
fn pin_search_offline_and_outdated() {
    let env = Env::new("flow");
    let (url, key) = registry(&env);
    env.config(&format!("[plugins]\nregistry_url = \"{url}\"\n"));

    // The key must be pinned first.
    let o = env.run(&["search", "hello"]);
    let (_, err) = text(&o);
    assert_eq!(o.status.code(), Some(1));
    assert!(err.contains("not pinned"), "{err}");

    let o = env.run(&["registry", "key", &key]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}{err}");
    assert!(
        out.contains("pinned registry key 3159454B54534554"),
        "{out}"
    );

    let o = env.run(&["search", "hello"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}{err}");
    // 1.0.0 is yanked: 1.1.0 is offered.
    assert!(
        out.contains("dev.example.hello") && out.contains("1.1.0"),
        "{out}"
    );
    assert!(!out.contains("ssh-tools"), "{out}");

    // Offline, with the registry gone: the verified cache answers.
    std::fs::remove_dir_all(env.root.join("registry")).unwrap();
    let o = env.run(&["search", "--offline", "ssh"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}{err}");
    // Only a pre-release exists, so nothing resolves without asking.
    assert!(out.contains("dev.example.ssh-tools"), "{out}");

    let (out, _) = text(&env.run(&["registry"]));
    assert!(out.contains("serial    42"), "{out}");

    // A plugin pinned at the yanked 1.0.0.
    std::fs::write(
        env.root.join("config/plugins.lock"),
        format!(
            "format = 1\n\n[[plugin]]\nid = \"dev.example.hello\"\nversion = \"1.0.0\"\nsha256 = \"{}\"\nsource = {{ kind = \"registry\", at = \"{url}\" }}\n",
            "00".repeat(32)
        ),
    )
    .unwrap();
    let o = env.run(&["outdated", "--offline"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}{err}");
    assert!(out.contains("1.0.0") && out.contains("-> 1.1.0"), "{out}");
    assert!(out.contains("installed version yanked"), "{out}");
    assert!(
        out.contains("new capabilities: ui.status, net:https://api.example.com/*"),
        "{out}"
    );
}

#[test]
fn a_tampered_registry_is_refused_and_the_cache_kept() {
    let env = Env::new("tamper");
    let (url, key) = registry(&env);
    env.config(&format!("[plugins]\nregistry_url = \"{url}\"\n"));
    assert!(env.run(&["registry", "key", &key]).status.success());
    assert!(env.run(&["search"]).status.success());
    // The registry now serves an index that does not verify.
    std::fs::copy(
        fixtures().join("tampered.index.json"),
        env.root.join("registry/v1/index.json"),
    )
    .unwrap();
    let o = env.run(&["search", "hello"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}{err}");
    assert!(err.contains("does not verify"), "{err}");
    assert!(err.contains("using the cached index"), "{err}");
    assert!(out.contains("dev.example.hello"), "{out}");
}
