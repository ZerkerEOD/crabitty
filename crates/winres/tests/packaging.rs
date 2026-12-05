//! The Windows packaging files (`packaging/windows/`, `scripts/windows/`)
//! are PowerShell, WiX and SignPath files that cannot read the brand crate,
//! so each names the product, its id and its programs itself. These tests
//! keep those names in step with the constants: a rename in the brand
//! crate that misses a packaging file fails here, instead of shipping an
//! installer that puts programs where the launcher does not look.

use std::path::{Path, PathBuf};

use crabitty_winres::brand;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    let p = repo().join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The version a person reads (`major.minor.patch`).
fn shown_version() -> String {
    let [a, b, c, _] = crabitty_winres::four_part(env!("CARGO_PKG_VERSION"));
    format!("{a}.{b}.{c}")
}

/// `file` has the line `$<var> = '<value>'`.
fn assert_assigns(file: &str, text: &str, var: &str, value: &str) {
    let line = format!("${var} = '{value}'");
    assert!(
        text.lines().any(|l| l.trim() == line),
        "{file} lacks the line {line}"
    );
}

// If a script named a program differently from the brand crate, the
// staged folder would hold a file the launcher never finds (or the
// installer would point PATH and the Start menu at a missing file): this
// shows every script's names equal to the constants.
#[test]
fn the_scripts_name_the_programs_as_the_brand_does() {
    let programs = [
        ("Binary", brand::BINARY_NAME),
        ("ConsoleBinary", brand::CONSOLE_BINARY_NAME),
        ("HelperBinary", brand::HELPER_BINARY_NAME),
        ("SessionBinary", brand::SESSION_BINARY_NAME),
        ("PaneHostBinary", brand::PANE_HOST_BINARY_NAME),
        ("PluginToolBinary", brand::PLUGIN_TOOL_BINARY_NAME),
    ];
    let uses: [(&str, &[&str]); 5] = [
        (
            "scripts/windows/stage.ps1",
            &[
                "Binary",
                "ConsoleBinary",
                "HelperBinary",
                "SessionBinary",
                "PaneHostBinary",
                "PluginToolBinary",
            ],
        ),
        ("scripts/windows/build-msi.ps1", &["Binary", "HelperBinary"]),
        (
            "scripts/windows/package-check.ps1",
            &[
                "Binary",
                "HelperBinary",
                "SessionBinary",
                "PaneHostBinary",
                "PluginToolBinary",
            ],
        ),
        (
            "packaging/windows/install.ps1",
            &["Binary", "SessionBinary"],
        ),
        ("packaging/windows/uninstall.ps1", &["Binary"]),
    ];
    for (file, vars) in uses {
        let text = read(file);
        for var in vars {
            let (_, value) = programs
                .iter()
                .find(|(v, _)| v == var)
                .expect("a known variable");
            assert_assigns(file, &text, var, value);
        }
    }
}

// If the product name or the application id drifted, the Start menu entry,
// the notifications' source and the uninstall checks would name another
// program than the one installed: this shows them equal everywhere.
#[test]
fn the_scripts_name_the_product_and_its_id_as_the_brand_does() {
    for file in [
        "scripts/windows/build-msi.ps1",
        "scripts/windows/package-check.ps1",
        "packaging/windows/install.ps1",
        "packaging/windows/uninstall.ps1",
    ] {
        let text = read(file);
        assert_assigns(file, &text, "ProductName", brand::PRODUCT_NAME);
        assert_assigns(file, &text, "AppId", brand::APP_ID);
    }
    let sign = read("scripts/windows/sign.ps1");
    assert_assigns("sign.ps1", &sign, "ProductName", brand::PRODUCT_NAME);
}

// If the installer's manufacturer, shown version or home page differed from
// what the programs carry, Settings would name another publisher or
// version than the files' properties: this shows them equal to the
// resource's values and the workspace's repository.
#[test]
fn the_installer_matches_the_programs_resources() {
    let file = "scripts/windows/build-msi.ps1";
    let text = read(file);
    assert_assigns(
        file,
        &text,
        "Manufacturer",
        &crabitty_winres::company_name(),
    );
    assert_assigns(file, &text, "ShownVersion", &shown_version());
    assert_assigns(file, &text, "HelpUrl", env!("CARGO_PKG_REPOSITORY"));
    let check = read("scripts/windows/package-check.ps1");
    assert_assigns(
        "package-check.ps1",
        &check,
        "ShownVersion",
        &shown_version(),
    );
}

// If the generated file list stopped giving the launcher the id the static
// source refers to, WiX would fail on an unknown file (or the custom
// actions and the Start menu entry would run another file): this shows
// both files using the same ids.
#[test]
fn the_static_source_and_the_generated_list_agree_on_the_launcher() {
    let wxs = read("packaging/windows/product.wxs");
    let msi = read("scripts/windows/build-msi.ps1");
    assert!(
        msi.contains("\"$Binary.exe\"       = 'LauncherExe'"),
        "build-msi.ps1 no longer gives the launcher the id LauncherExe"
    );
    assert!(
        wxs.contains("Target=\"[#LauncherExe]\""),
        "Start menu target"
    );
    assert_eq!(
        wxs.matches("FileRef=\"LauncherExe\"").count(),
        3,
        "the three custom actions run the launcher"
    );
    assert!(wxs.contains("Scope=\"perUser\""), "per-user package");
    assert!(
        wxs.contains("<ComponentGroupRef Id=\"StagedFiles\" />")
            && msi.contains("<ComponentGroup Id=\"StagedFiles\">"),
        "the generated component group is referenced"
    );
}

// If SignPath's rules asked for another product name or version than the
// programs carry, every signing request would be refused: this shows the
// rules equal to the resource's values.
#[test]
fn the_signing_rules_match_the_programs_resources() {
    let text = read("packaging/windows/signpath-artifact-configuration.xml");
    let name = format!("product-name=\"{}\"", brand::PRODUCT_NAME);
    let version = format!("product-version=\"{}\"", shown_version());
    let includes: Vec<&str> = text
        .lines()
        .filter(|l| l.trim_start().starts_with("<include "))
        .collect();
    assert!(!includes.is_empty(), "no include rules");
    for l in includes {
        assert!(l.contains(&name), "{l}");
        assert!(l.contains(&version), "{l}");
    }
}
