//! `scripts/install-linux.sh` (the `just install-user` recipe) run into a
//! temporary staging root with stand-in binaries: the installed copy's
//! helpers find the bundled plugins the script laid out, and the files
//! that name paths (desktop entry, user unit) name the install prefix.
#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crabitty_config::dirs::AppDirs;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn stub(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// `(plugin id, Linux entry)` of each repository plugin; the entry is
/// `None` for a component plugin.
fn repo_plugins() -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for d in std::fs::read_dir(repo().join("plugins")).unwrap() {
        let d = d.unwrap().path();
        let manifest = [d.join("plugin.toml"), d.join("pkg").join("plugin.toml")]
            .into_iter()
            .find(|m| m.is_file());
        let Some(manifest) = manifest else { continue };
        let text = std::fs::read_to_string(&manifest).unwrap();
        let value: toml::Table = text.parse().unwrap();
        let id = value["id"].as_str().unwrap().to_owned();
        let linux = value
            .get("entry")
            .and_then(|e| e.get("linux"))
            .and_then(|l| l.as_str())
            .map(str::to_owned);
        out.push((id, linux));
    }
    out
}

fn run(action: &str, home: &Path, destdir: &Path, prefix: Option<&Path>, bin: &Path) {
    let mut cmd = Command::new("bash");
    cmd.arg(repo().join("scripts/install-linux.sh"))
        .arg(action)
        .env("HOME", home)
        .env("DESTDIR", destdir)
        .env("NO_BUILD", "1")
        .env("BIN_DIR", bin)
        .env_remove("PREFIX")
        .env_remove("SYSTEMD_USER_DIR")
        .env_remove("TERMINFO_DIR");
    if let Some(p) = prefix {
        cmd.env("PREFIX", p);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{action}: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `base` joined with an absolute `path` (DESTDIR semantics).
fn under(base: &Path, path: &Path) -> PathBuf {
    base.join(path.strip_prefix("/").unwrap())
}

fn check_install(prefix: Option<&str>, tag: &str) {
    let base = std::env::temp_dir().join(format!("install-layout-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    let destdir = base.join("stage");
    let bin = base.join("bin");
    std::fs::create_dir_all(&home).unwrap();
    let dir = crabitty_brand::DIR_NAME;
    let app_id = crabitty_brand::APP_ID;

    for name in [
        crabitty_brand::BINARY_NAME,
        crabitty_brand::HELPER_BINARY_NAME,
        crabitty_brand::GUI_BINARY_NAME,
        crabitty_brand::SESSION_BINARY_NAME,
        crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
    ] {
        stub(&bin.join(name));
    }
    let plugins = repo_plugins();
    assert!(!plugins.is_empty());
    for (_, entry) in &plugins {
        if let Some(e) = entry {
            stub(&bin.join(Path::new(e).file_name().unwrap()));
        }
    }

    let prefix_path = match prefix {
        Some(p) => PathBuf::from(p),
        None => home.join(".local"),
    };
    let root = under(&destdir, &prefix_path);
    // An earlier install left the large drawing in scalable/apps.
    let stale = root
        .join("share/icons/hicolor/scalable/apps")
        .join(format!("{app_id}.svg"));
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, "<svg/>").unwrap();
    run("install", &home, &destdir, prefix.map(Path::new), &bin);
    let lib = root.join("lib").join(dir);

    // The launcher and its helpers where the launcher looks for them.
    assert!(root.join("bin").join(crabitty_brand::BINARY_NAME).is_file());
    assert!(
        root.join("bin")
            .join(crabitty_brand::HELPER_BINARY_NAME)
            .is_file()
    );
    for h in [
        crabitty_brand::GUI_BINARY_NAME,
        crabitty_brand::SESSION_BINARY_NAME,
        crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
    ] {
        assert!(lib.join(h).is_file(), "{h} not in {}", lib.display());
    }

    // Every helper finds the bundled plugins, and every repository plugin
    // is there with its manifest and entry.
    let env = |k: &str| (k == "HOME").then(|| OsString::from(&home));
    for h in [
        crabitty_brand::GUI_BINARY_NAME,
        crabitty_brand::SESSION_BINARY_NAME,
        crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
    ] {
        let d = AppDirs::resolve(false, &env, Some(&lib.join(h))).unwrap();
        assert_eq!(d.bundled.as_deref(), Some(lib.join("plugins").as_path()));
    }
    for (id, entry) in &plugins {
        let p = lib.join("plugins").join(id);
        assert!(p.join("plugin.toml").is_file(), "{id} manifest");
        if let Some(e) = entry {
            assert!(p.join(e).is_file(), "{id} entry {e}");
        }
    }

    // Paths written into files name the prefix, not the staging root.
    let desktop = std::fs::read_to_string(
        root.join("share/applications")
            .join(format!("{app_id}.desktop")),
    )
    .unwrap();
    let launcher = prefix_path.join("bin").join(crabitty_brand::BINARY_NAME);
    assert!(
        desktop
            .lines()
            .any(|l| l == format!("Exec={}", launcher.display())),
        "{desktop}"
    );
    assert!(
        root.join("share/metainfo")
            .join(format!("{app_id}.metainfo.xml"))
            .is_file()
    );
    // The large drawing answers 64 pixels and up. It is not in
    // scalable/apps, which answers every size and which a shell that keeps
    // one file per icon name takes first.
    let large = root
        .join("share/icons/hicolor/512x512/apps")
        .join(format!("{app_id}.svg"));
    assert!(large.is_file());
    assert!(!stale.exists(), "large icon left in scalable/apps");
    assert!(
        root.join("share/icons/hicolor/symbolic/apps")
            .join(format!("{app_id}-symbolic.svg"))
            .is_file()
    );
    // The small sizes have their own drawing, also at a display scale of 2.
    let sized = |size: u32, scale: &str| {
        root.join(format!("share/icons/hicolor/{size}x{size}{scale}/apps"))
            .join(format!("{app_id}.svg"))
    };
    let sizes = [16, 22, 24, 32, 48];
    let scales = ["", "@2"];
    for size in sizes {
        for scale in scales {
            assert!(sized(size, scale).is_file(), "{size}{scale} px icon");
        }
    }
    // systemd's user load path has <home>/.local/share/systemd/user and
    // <prefix>/lib/systemd/user only for the system prefixes: a prefix
    // that ends in /.local (this home's or, packaging, another's) puts the
    // unit under share.
    let unit_dir = if prefix.is_none_or(|p| p.ends_with("/.local")) {
        root.join("share/systemd/user")
    } else {
        root.join("lib/systemd/user")
    };
    let unit_name = format!(
        "{}-{}.service",
        crabitty_brand::BINARY_NAME,
        crabitty_brand::SESSION_SOCKET_NAME
    );
    let unit = std::fs::read_to_string(unit_dir.join(&unit_name)).unwrap();
    let exec = format!(
        "ExecStart={} daemon --foreground",
        prefix_path
            .join("lib")
            .join(dir)
            .join(crabitty_brand::SESSION_BINARY_NAME)
            .display()
    );
    assert!(unit.lines().any(|l| l == exec), "{unit}");

    // Uninstall removes all of it.
    run("uninstall", &home, &destdir, prefix.map(Path::new), &bin);
    assert!(!lib.exists());
    assert!(!root.join("bin").join(crabitty_brand::BINARY_NAME).exists());
    assert!(
        !root
            .join("bin")
            .join(crabitty_brand::HELPER_BINARY_NAME)
            .exists()
    );
    assert!(!unit_dir.join(&unit_name).exists());
    assert!(
        !root
            .join("share/applications")
            .join(format!("{app_id}.desktop"))
            .exists()
    );
    assert!(!large.exists(), "large icon left behind");
    for size in sizes {
        for scale in scales {
            let left = sized(size, scale);
            assert!(!left.exists(), "{size}{scale} px icon left behind");
        }
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_per_user_install_finds_its_bundled_plugins() {
    check_install(None, "user");
}

#[test]
fn a_packaged_install_finds_its_bundled_plugins() {
    check_install(Some("/usr"), "usr");
}

#[test]
fn a_staged_install_into_another_homes_local_puts_the_unit_on_the_user_load_path() {
    check_install(Some("/home/builder/.local"), "other-home");
}
