//! The package subcommands end to end through the binary, with every
//! directory (HOME and the XDG directories) inside a temporary directory:
//! pack, sign, verify, install, list, info, grants, enable/disable on a
//! config with comments, dev, sync from a lock file, remove. Offline: no
//! command here makes a network request.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermitty_plugin_package::sign::SecretKey;

/// The tool binary next to this test's directory (`target/<profile>/`),
/// which Cargo builds before running integration tests.
fn tool() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().join(format!(
        "{}{}",
        hermitty_brand::PLUGIN_TOOL_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "hplugtool-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(tool());
        c.args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("LOCALAPPDATA", self.0.join("local"))
            .env("APPDATA", self.0.join("config"));
        // Windows processes need it to start.
        if let Some(v) = std::env::var_os("SYSTEMROOT") {
            c.env("SYSTEMROOT", v);
        }
        c.envs(env.iter().copied());
        c.output().unwrap()
    }

    /// The archive cache directory of this home.
    fn archive_cache(&self) -> String {
        let dir = hermitty_brand::DIR_NAME;
        let p = if cfg!(windows) {
            self.0.join("local").join(dir).join("cache")
        } else {
            self.0.join("cache").join(dir)
        };
        p.join("plugins")
            .join("archives")
            .to_string_lossy()
            .into_owned()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.success(),
            "{args:?} failed:\n{}\n{}",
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

    fn json(&self, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    fn config_file(&self) -> PathBuf {
        // XDG_CONFIG_HOME and APPDATA both point at `config`.
        self.0
            .join("config")
            .join(hermitty_brand::DIR_NAME)
            .join("config.toml")
    }

    fn path(&self, p: &str) -> String {
        self.0.join(p).to_string_lossy().into_owned()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = hermitty_plugin_package::fsutil::remove_tree(&self.0);
    }
}

fn plugin_dir(root: &Path, id: &str, version: &str, caps: &[&str]) -> PathBuf {
    let d = root.join(format!("src-{id}-{version}"));
    std::fs::create_dir_all(d.join("assets")).unwrap();
    let caps: Vec<String> = caps.iter().map(|c| format!("{c:?}")).collect();
    std::fs::write(
        d.join("plugin.toml"),
        format!(
            "manifest = 1\nid = \"{id}\"\nname = \"Tool Test\"\nversion = \"{version}\"\n\
             api = \"1.0\"\nkind = \"component\"\ncapabilities = [{}]\n\n[entry]\ncomponent = \"p.wasm\"\n",
            caps.join(", ")
        ),
    )
    .unwrap();
    std::fs::write(d.join("p.wasm"), format!("\0asm {version}")).unwrap();
    std::fs::write(d.join("assets/a.txt"), "a").unwrap();
    d
}

const ID: &str = "dev.example.tool";

#[test]
fn pack_sign_install_inspect_remove() {
    let h = Home::new("flow");
    let src = plugin_dir(
        &h.0,
        ID,
        "1.0.0",
        &["ui.notify", "scrollback.read", "pty.write:any"],
    );
    let pkg = h.path("p.pkg");
    h.ok(&["pack", &src.to_string_lossy(), &pkg]);

    // Throwaway key, written only inside the temporary directory.
    let sk = SecretKey::from_seed([42; 32], *b"testkey!");
    let key_file = h.path("test.key");
    std::fs::write(&key_file, sk.to_file()).unwrap();
    let pub_file = h.path("test.pub");
    std::fs::write(&pub_file, sk.public_key_file()).unwrap();
    let out = h.ok(&["sign", &pkg, "--key", &key_file]);
    assert!(out.contains(&format!("id={ID} version=1.0.0")), "{out}");
    // The existing `verify` (minisign-verify) accepts it.
    let out = h.ok(&[
        "verify",
        &pkg,
        &format!("{pkg}.minisig"),
        "--key",
        &sk.public_key(),
    ]);
    assert!(out.contains("good signature"), "{out}");

    // Without the key: refused with a hint, nothing installed.
    let err = h.fails(&["install", &pkg, "--yes"]);
    assert!(err.contains("--key"), "{err}");
    // Non-interactive without --yes: not installed.
    h.fails(&["install", &pkg, "--key", &pub_file]);
    let out = h.ok(&[
        "install",
        &pkg,
        "--key",
        &pub_file,
        "--yes",
        "--grant",
        "scrollback.read",
    ]);
    assert!(out.contains("never granted at this trust level"), "{out}");
    assert!(out.contains("installed dev.example.tool 1.0.0"), "{out}");

    let list = h.json(&["list", "--json"]);
    assert_eq!(list[0]["id"], ID);
    assert_eq!(list[0]["trust"], "signed");
    assert_eq!(list[0]["enabled"], true);
    let info = h.json(&["info", ID, "--json"]);
    assert_eq!(info["key"], sk.public_key());
    let caps = info["capabilities"].as_array().unwrap();
    let granted: Vec<&str> = caps
        .iter()
        .filter(|c| c["granted"] == true)
        .map(|c| c["capability"].as_str().unwrap())
        .collect();
    assert_eq!(granted, vec!["ui.notify", "scrollback.read"]);
    assert!(
        caps.iter()
            .any(|c| c["capability"] == "pty.write:any" && c["mode"] == "never")
    );

    // grants: revoke, refuse a never cell, grant again.
    h.ok(&["grants", ID, "--revoke", "scrollback.read"]);
    let g = h.json(&["grants", ID, "--json"]);
    let row = |g: &serde_json::Value, c: &str| {
        g["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["capability"] == c)
            .unwrap()
            .clone()
    };
    assert_eq!(row(&g, "scrollback.read")["granted"], false);
    let err = h.fails(&["grants", ID, "--grant", "pty.write:any"]);
    assert!(err.contains("never"), "{err}");
    h.ok(&["grants", ID, "--grant", "scrollback.read"]);
    assert_eq!(
        row(&h.json(&["grants", ID, "--json"]), "scrollback.read")["granted"],
        true
    );
    let text = h.ok(&["grants", ID]);
    assert!(text.contains("granted (individual"), "{text}");

    // Same package again: nothing to do. A downgrade needs the flag.
    assert!(h.ok(&["install", &pkg, "--yes"]).contains("nothing to do"));
    let src2 = plugin_dir(&h.0, ID, "2.0.0", &["ui.notify"]);
    let pkg2 = h.path("p2.pkg");
    h.ok(&["pack", &src2.to_string_lossy(), &pkg2]);
    // Unsigned update of a signed plugin: refused without the flag.
    let err = h.fails(&["install", &pkg2, "--yes"]);
    assert!(err.contains("--allow-key-change"), "{err}");
    h.ok(&["sign", &pkg2, "--key", &key_file]);
    h.ok(&["install", &pkg2, "--yes"]);
    let err = h.fails(&["install", &pkg, "--yes"]);
    assert!(err.contains("--allow-downgrade"), "{err}");
    h.ok(&["install", &pkg, "--yes", "--allow-downgrade"]);
    assert_eq!(h.json(&["info", ID, "--json"])["highest"], "2.0.0");

    // Remove; --purge needs --yes without a terminal.
    h.fails(&["remove", ID, "--purge"]);
    h.ok(&["remove", ID, "--purge", "--yes"]);
    assert_eq!(h.json(&["list", "--json"]), serde_json::json!([]));
    h.fails(&["remove", ID]);
}

#[test]
fn enable_disable_round_trip_keeps_comments() {
    let h = Home::new("enable");
    let cfg = h.config_file();
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    let original = "# my settings\n[font]\nsize = 13 # big enough\n\n# plugins I tried\n[plugins]\n# keep this one off\ndisabled = [\"dev.example.other\"] # noisy\nallow_untrusted = true\n";
    std::fs::write(&cfg, original).unwrap();
    h.ok(&["disable", ID]);
    let t = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        t.contains("# my settings")
            && t.contains("# big enough")
            && t.contains("# keep this one off")
            && t.contains("# noisy"),
        "{t}"
    );
    assert!(
        t.contains(&format!("\"dev.example.other\", \"{ID}\"")),
        "{t}"
    );
    assert_eq!(h.json(&["list", "--json"]), serde_json::json!([]));
    assert!(h.ok(&["disable", ID]).contains("already disabled"));
    h.ok(&["enable", ID]);
    let t = std::fs::read_to_string(&cfg).unwrap();
    assert_eq!(t, original, "enable restores the file byte for byte");
    // A config that does not exist yet is created.
    std::fs::remove_file(&cfg).unwrap();
    h.ok(&["disable", ID]);
    assert!(std::fs::read_to_string(&cfg).unwrap().contains(ID));
    h.fails(&["disable", "Not An Id"]);
}

#[test]
fn untrusted_blocked_by_config_and_dev_registration() {
    let h = Home::new("untrusted");
    let src = plugin_dir(&h.0, ID, "1.0.0", &["ui.notify"]);
    let pkg = h.path("p.pkg");
    h.ok(&["pack", &src.to_string_lossy(), &pkg]);
    let cfg = h.config_file();
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "[plugins]\nallow_untrusted = false\n").unwrap();
    let err = h.fails(&["install", &pkg, "--yes"]);
    assert!(err.contains("allow_untrusted"), "{err}");
    std::fs::write(&cfg, "[plugins]\nallow_untrusted = true\n").unwrap();

    // dev DIR: registered, listed as unsigned dev; disabled until
    // developer_mode is on.
    let out = h.ok(&["dev", &src.to_string_lossy()]);
    assert!(out.contains("developer_mode"), "{out}");
    let list = h.json(&["list", "--json"]);
    assert_eq!(
        (list[0]["origin"].as_str(), list[0]["enabled"].as_bool()),
        (Some("dev"), Some(false))
    );
    std::fs::write(&cfg, "[plugins]\ndeveloper_mode = true\n").unwrap();
    assert_eq!(h.json(&["list", "--json"])[0]["enabled"], true);
    // Installing the same id is refused while registered.
    assert!(
        h.fails(&["install", &pkg, "--yes"])
            .contains("development directory")
    );
    h.ok(&["dev", "--remove", ID]);
    h.ok(&["install", &pkg, "--yes"]);
    // Installing by id needs the registry: refused offline, clearly.
    assert!(
        h.fails(&["install", "dev.example.elsewhere"])
            .contains("registry")
    );
}

#[test]
fn sync_installs_what_the_lock_file_pins() {
    let a = Home::new("sync-a");
    let src = plugin_dir(&a.0, ID, "1.2.3", &["ui.notify"]);
    let pkg = a.path("p.pkg");
    a.ok(&["pack", &src.to_string_lossy(), &pkg]);
    a.ok(&["install", &pkg, "--yes"]);
    let lock =
        a.0.join("config")
            .join(hermitty_brand::DIR_NAME)
            .join("plugins.lock");
    let text = std::fs::read_to_string(&lock).unwrap();
    assert!(text.contains("1.2.3"), "{text}");

    let b = Home::new("sync-b");
    let lock_b =
        b.0.join("config")
            .join(hermitty_brand::DIR_NAME)
            .join("plugins.lock");
    std::fs::create_dir_all(lock_b.parent().unwrap()).unwrap();
    std::fs::write(&lock_b, &text).unwrap();
    // Without the archive: reported, exit 1.
    let err = b.fails(&["sync", "--yes"]);
    assert!(err.contains("not found"), "{err}");
    // From a directory holding it (here: machine A's archive cache).
    let cache = a.archive_cache();
    b.ok(&["sync", "--from", &cache, "--yes"]);
    let list = b.json(&["list", "--json"]);
    assert_eq!(
        (list[0]["id"].as_str(), list[0]["version"].as_str()),
        (Some(ID), Some("1.2.3"))
    );
    assert!(b.ok(&["sync"]).contains("up to date"));
    assert_eq!(std::fs::read_to_string(&lock_b).unwrap(), text);
}

#[test]
fn pack_refuses_what_install_would_refuse() {
    let h = Home::new("pack");
    let src = plugin_dir(&h.0, ID, "1.0.0", &[]);
    std::fs::write(src.join(".hidden"), "x").unwrap();
    assert!(
        h.fails(&["pack", &src.to_string_lossy(), &h.path("x.pkg")])
            .contains("hidden")
    );
    std::fs::remove_file(src.join(".hidden")).unwrap();
    std::fs::remove_file(src.join("p.wasm")).unwrap();
    assert!(
        h.fails(&["pack", &src.to_string_lossy(), &h.path("x.pkg")])
            .contains("p.wasm")
    );
}

/// `remove --purge` deletes the plugin's keychain entries and nothing
/// else (spec 6.8), against a fake Secret Service on a private bus.
#[cfg(target_os = "linux")]
#[test]
fn purge_removes_the_plugins_keychain_entries() {
    use hermitty_keychain::fake::{Fake, FakeItem, PrivateBus};
    let h = Home::new("purge");
    let src = plugin_dir(&h.0, ID, "1.0.0", &["secrets"]);
    let pkg = h.path("p.pkg");
    h.ok(&["pack", &src.to_string_lossy(), &pkg]);
    h.ok(&["install", &pkg, "--yes"]);
    let bus = PrivateBus::start(&h.0.join("bus")).unwrap();
    let item = |service: String, account: &str| FakeItem {
        path: String::new(),
        attributes: [
            ("xdg:schema".to_owned(), hermitty_keychain::schema()),
            ("service".to_owned(), service),
            ("account".to_owned(), account.to_owned()),
        ]
        .into_iter()
        .collect(),
        value: b"v".to_vec(),
        locked: false,
    };
    let mine = hermitty_plugin_host::seams::secret_service(ID);
    let other = hermitty_plugin_host::seams::secret_service("dev.example.other");
    let fake = Fake::start(
        &bus.address,
        vec![
            item(mine.clone(), "a"),
            item(mine, "b"),
            item(other.clone(), "a"),
        ],
    )
    .unwrap();
    let o = h.run_env(
        &["remove", ID, "--purge", "--yes"],
        &[("DBUS_SESSION_BUS_ADDRESS", bus.address.as_str())],
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        o.status.success(),
        "{out}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(out.contains("removed 2 keychain entries"), "{out}");
    let left = fake.items();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].attributes.get("service"), Some(&other));
}
