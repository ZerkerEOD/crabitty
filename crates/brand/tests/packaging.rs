//! The Linux packaging files (`packaging/`) are written by hand, so this
//! test keeps them in step with the constants of this crate: a rename here
//! that misses a packaging file fails here.

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    let p = repo().join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The value of `key=` in the `[Desktop Entry]` group.
fn desktop_value<'a>(file: &'a str, key: &str) -> Option<&'a str> {
    let mut in_main = false;
    for line in file.lines() {
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if in_main && let Some(v) = line.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
            return Some(v);
        }
    }
    None
}

#[test]
fn desktop_entry_matches_the_brand() {
    let file = read(&format!(
        "packaging/linux/{}.desktop",
        crabitty_brand::APP_ID
    ));
    let v = |k| desktop_value(&file, k).unwrap_or_else(|| panic!("{k} missing"));
    assert_eq!(v("Type"), "Application");
    assert_eq!(v("Name"), crabitty_brand::PRODUCT_NAME);
    assert_eq!(v("Exec"), crabitty_brand::BINARY_NAME);
    assert_eq!(v("TryExec"), crabitty_brand::BINARY_NAME);
    // The icon theme name, the Wayland app id and the X11 WM_CLASS the
    // GTK host sets (`g_set_prgname(APP_ID)`) are all the app id, so the
    // launcher shows the icon and groups the windows.
    assert_eq!(v("Icon"), crabitty_brand::APP_ID);
    assert_eq!(v("StartupWMClass"), crabitty_brand::APP_ID);
    assert_eq!(v("Terminal"), "false");
    assert!(v("Categories").split(';').any(|c| c == "TerminalEmulator"));
}

#[test]
fn metainfo_matches_the_brand() {
    let file = read(&format!(
        "packaging/linux/{}.metainfo.xml",
        crabitty_brand::APP_ID
    ));
    for needle in [
        format!("<id>{}</id>", crabitty_brand::APP_ID),
        format!("<name>{}</name>", crabitty_brand::PRODUCT_NAME),
        format!(
            "<launchable type=\"desktop-id\">{}.desktop</launchable>",
            crabitty_brand::APP_ID
        ),
        format!("<binary>{}</binary>", crabitty_brand::BINARY_NAME),
    ] {
        assert!(file.contains(&needle), "metainfo lacks {needle}");
    }
}

#[test]
fn icons_are_named_by_the_app_id() {
    for name in [
        format!("{}.svg", crabitty_brand::APP_ID),
        format!("{}-symbolic.svg", crabitty_brand::APP_ID),
    ] {
        let svg = read(&format!("packaging/linux/icons/{name}"));
        assert!(svg.contains("<svg"), "{name} is not an SVG");
    }
    // The symbolic icon is one recolourable colour: fills only.
    let symbolic = read(&format!(
        "packaging/linux/icons/{}-symbolic.svg",
        crabitty_brand::APP_ID
    ));
    assert!(!symbolic.contains("stroke"), "symbolic icon uses strokes");
}

/// The sizes `scripts/install-linux.sh` installs beside the scalable icon,
/// each drawn for its own pixel grid.
#[test]
fn sized_icons_are_named_by_the_app_id() {
    for size in [16, 22, 24, 32, 48] {
        let rel = format!(
            "packaging/linux/icons/hicolor/{size}x{size}/apps/{}.svg",
            crabitty_brand::APP_ID
        );
        let svg = read(&rel);
        assert!(
            svg.contains(&format!("width=\"{size}\" height=\"{size}\"")),
            "{rel} is not {size} pixels"
        );
    }
}

#[test]
fn systemd_unit_names_the_session_executable() {
    let unit = read(&format!(
        "packaging/systemd/{}-{}.service",
        crabitty_brand::BINARY_NAME,
        crabitty_brand::SESSION_SOCKET_NAME
    ));
    // scripts/install-linux.sh rewrites this prefix for other installs.
    let exec = format!(
        "ExecStart=/usr/lib/{}/{} daemon --foreground",
        crabitty_brand::DIR_NAME,
        crabitty_brand::SESSION_BINARY_NAME
    );
    assert!(unit.lines().any(|l| l == exec), "unit lacks {exec}");
}

#[test]
fn terminfo_source_is_named_by_the_term_name() {
    let src = read(&format!("terminfo/{}.terminfo", crabitty_brand::TERM_NAME));
    assert!(
        src.lines()
            .any(|l| l.starts_with(&format!("{}|", crabitty_brand::TERM_NAME))),
        "terminfo entry name"
    );
}
