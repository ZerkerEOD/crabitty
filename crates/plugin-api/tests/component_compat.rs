//! Built components against the live WIT (remote-sessions spec 16.2: "a 1.0
//! plugin links unchanged"; plugins spec 6.10).
//!
//! - The committed 1.0-draft components (the test kit's fixtures, built by
//!   the Phase 4 SDKs) still link against the `plugin` world, and against
//!   `plugin-ext`: every interface they import is still there with the
//!   same functions and types, and the `guest` export the host calls is
//!   unchanged.
//! - A component built with the 1.1 SDK (`tests/fixtures/sdk-1.1-template.wasm`,
//!   the Rust template built for the world `plugin-ext`) imports only 1.0
//!   interfaces, so it links on a host that serves only `plugin`; its extra
//!   exports are all 1.1 export interfaces, which such a host ignores.
//! - Both also link against `plugin-ext2` (API 1.2), `plugin-ext3` (API
//!   1.3), `plugin-ext4` (API 1.4), `plugin-ext6` (API 1.6),
//!   `plugin-ext7` (API 1.7) and `plugin-ext8` (API 1.8, the world the
//!   host serves): an older component runs on the newer host unchanged.
//! - A component built with the 1.2 SDK (`tests/fixtures/sdk-1.2-template.wasm`,
//!   the same template built for the world `plugin-ext2`) still imports
//!   only 1.0 interfaces, so it links on hosts that serve `plugin` or
//!   `plugin-ext`; its one new export is `windows-guest`. It links on a
//!   host serving `plugin-ext3`, `plugin-ext4`, `plugin-ext6`,
//!   `plugin-ext7` or `plugin-ext8` too.
//! - A component that calls the API 1.7 interface `ui2`
//!   (`tests/fixtures/sdk-1.7-status-icon.wasm`: the bundled agents
//!   plugin's window part as the 1.7 SDK built it, kept as it was) links
//!   on hosts that serve `plugin-ext7` or a newer world and on no older
//!   one, so a change of `ui2` (a case added to its list of icons) fails
//!   here.
//!
//! This is the type-level half of "an old plugin still loads"; the test
//! kit's conformance tests instantiate the same fixtures in the real host.
//! Rebuild the newest fixture after an SDK change with
//! `cargo build --release --target wasm32-wasip2` in `sdk/rust/template`
//! and copy `hello_plugin.wasm` here; the 1.1 fixture stays as it was
//! built by the 1.1 SDK.

mod wit_render;

use std::path::{Path, PathBuf};

use wit_parser::decoding::{DecodedWasm, decode};
use wit_parser::{InterfaceId, PackageId, Resolve, WorldId, WorldItem, WorldKey};
use wit_render::{render, render_fn};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn load(dir: &Path) -> (Resolve, PackageId) {
    let mut r = Resolve::default();
    let (pkg, _) = r
        .push_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e:?}", dir.display()));
    (r, pkg)
}

fn world(r: &Resolve, pkg: PackageId, name: &str) -> WorldId {
    *r.packages[pkg]
        .worlds
        .get(name)
        .unwrap_or_else(|| panic!("no world {name}"))
}

/// Interfaces of our package in a world's imports or exports, by name.
fn named(
    r: &Resolve,
    items: &wit_parser::IndexMap<WorldKey, WorldItem>,
) -> Vec<(String, InterfaceId)> {
    items
        .iter()
        .filter_map(|(k, i)| match (k, i) {
            (WorldKey::Interface(_), WorldItem::Interface { id, .. }) => {
                let iface = &r.interfaces[*id];
                let pkg = &r.packages[iface.package?].name;
                (format!("{}:{}", pkg.namespace, pkg.name) == crabitty_plugin_api::wit_package())
                    .then(|| Some((iface.name.clone()?, *id)))
                    .flatten()
            }
            _ => None,
        })
        .collect()
}

/// Compares an interface of a component with the live one: every function
/// and type the component has must be in the live interface, identical.
fn same(
    cr: &Resolve,
    cid: InterfaceId,
    lr: &Resolve,
    lid: InterfaceId,
    what: &str,
    out: &mut Vec<String>,
) {
    let (c, l) = (&cr.interfaces[cid], &lr.interfaces[lid]);
    for (name, f) in &c.functions {
        match l.functions.get(name) {
            Some(lf) if render_fn(lr, lf) == render_fn(cr, f) => {}
            Some(_) => out.push(format!("{what}: function {name} changed")),
            None => out.push(format!("{what}: function {name} is gone")),
        }
    }
    for (name, t) in &c.types {
        match l.types.get(name) {
            Some(lt)
                if render(lr, &wit_parser::Type::Id(*lt))
                    == render(cr, &wit_parser::Type::Id(*t)) => {}
            Some(_) => out.push(format!("{what}: type {name} changed")),
            None => out.push(format!("{what}: type {name} is gone")),
        }
    }
}

/// Every reason the component would not link on a host serving exactly
/// world `target` of the package in `live` (empty: it links).
fn link_problems(component: &[u8], live: &Path, target: &str) -> Vec<String> {
    let (cr, cw) = match decode(component) {
        Ok(DecodedWasm::Component(r, w)) => (r, w),
        Ok(_) => return vec!["not a component".into()],
        Err(e) => return vec![format!("does not decode: {e:?}")],
    };
    let (lr, pkg) = load(live);
    let lw = &lr.worlds[world(&lr, pkg, target)];
    let ext = &lr.worlds[world(&lr, pkg, crabitty_plugin_api::worlds::NEWEST_PLUGIN)];
    let live_version = lr.packages[pkg].name.version.clone();
    let mut out = Vec::new();
    let host_imports = named(&lr, &lw.imports);
    let host_exports = named(&lr, &lw.exports);
    let ext_exports = named(&lr, &ext.exports);
    let cworld = &cr.worlds[cw];
    for (name, cid) in named(&cr, &cworld.imports) {
        let cpkg = cr.interfaces[cid]
            .package
            .map(|p| cr.packages[p].name.version.clone());
        if cpkg != Some(live_version.clone()) {
            out.push(format!("import {name}: package version {cpkg:?}"));
        }
        match host_imports.iter().find(|(n, _)| *n == name) {
            Some((_, lid)) => same(&cr, cid, &lr, *lid, &format!("import {name}"), &mut out),
            None => out.push(format!("import {name}: not served by world {target}")),
        }
    }
    let cexports = named(&cr, &cworld.exports);
    for (name, cid) in &cexports {
        if let Some((_, lid)) = host_exports.iter().find(|(n, _)| n == name) {
            same(&cr, *cid, &lr, *lid, &format!("export {name}"), &mut out);
            // The host calls every function of the exports it knows.
            let have = &cr.interfaces[*cid].functions;
            for f in lr.interfaces[*lid].functions.keys() {
                if !have.contains_key(f) {
                    out.push(format!("export {name}: function {f} missing"));
                }
            }
        } else if !ext_exports.iter().any(|(n, _)| n == name) {
            out.push(format!("export {name}: not an export of the API"));
        }
    }
    if !cexports.iter().any(|(n, _)| n == "guest") {
        out.push("export guest: missing".into());
    }
    out
}

fn live_wit() -> PathBuf {
    crate_dir().join("wit")
}

/// The test kit's one component that calls the API 1.2 interfaces
/// (`sdk/rust/examples/windows`); every other one there is older.
const WINDOWS_EXAMPLE: &str = "windows.wasm";

/// The 1.0-draft components committed by Phase 4 (Rust and Go SDKs, the
/// host's probe).
fn old_fixtures() -> Vec<(String, Vec<u8>)> {
    let dir = crate_dir().join("../plugin-testkit/fixtures");
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".wasm") && name != WINDOWS_EXAMPLE
        })
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

#[test]
fn draft_1_0_components_still_link() {
    let fixtures = old_fixtures();
    assert!(
        fixtures.len() >= 5,
        "expected the test kit's components, found {}",
        fixtures.len()
    );
    for (name, bytes) in &fixtures {
        for target in [
            crabitty_plugin_api::worlds::PLUGIN,
            crabitty_plugin_api::worlds::PLUGIN_EXT,
            crabitty_plugin_api::worlds::PLUGIN_EXT2,
            crabitty_plugin_api::worlds::PLUGIN_EXT3,
            crabitty_plugin_api::worlds::PLUGIN_EXT4,
            crabitty_plugin_api::worlds::PLUGIN_EXT6,
            crabitty_plugin_api::worlds::PLUGIN_EXT7,
            crabitty_plugin_api::worlds::PLUGIN_EXT8,
        ] {
            let p = link_problems(bytes, &live_wit(), target);
            assert!(p.is_empty(), "{name} against {target}: {p:#?}");
        }
    }
}

#[test]
fn a_1_1_sdk_component_links_on_a_1_0_host() {
    let bytes = std::fs::read(crate_dir().join("tests/fixtures/sdk-1.1-template.wasm")).unwrap();
    for target in [
        crabitty_plugin_api::worlds::PLUGIN,
        crabitty_plugin_api::worlds::PLUGIN_EXT,
        crabitty_plugin_api::worlds::PLUGIN_EXT2,
        crabitty_plugin_api::worlds::PLUGIN_EXT3,
        crabitty_plugin_api::worlds::PLUGIN_EXT4,
        crabitty_plugin_api::worlds::PLUGIN_EXT6,
        crabitty_plugin_api::worlds::PLUGIN_EXT7,
        crabitty_plugin_api::worlds::PLUGIN_EXT8,
    ] {
        let p = link_problems(&bytes, &live_wit(), target);
        assert!(p.is_empty(), "against {target}: {p:#?}");
    }
    // It does export the 1.1 interfaces (the SDK's defaults).
    let Ok(DecodedWasm::Component(r, w)) = decode(&bytes) else {
        panic!("not a component")
    };
    let exports: Vec<String> = named(&r, &r.worlds[w].exports)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for e in [
        "events2-guest",
        "hooks-guest",
        "channels-guest",
        "notify-channel",
        "terminal2-guest",
    ] {
        assert!(
            exports.iter().any(|x| x == e),
            "{e} not exported: {exports:?}"
        );
    }
}

#[test]
fn a_1_2_sdk_component_links_on_older_hosts() {
    let bytes = std::fs::read(crate_dir().join("tests/fixtures/sdk-1.2-template.wasm")).unwrap();
    for target in [
        crabitty_plugin_api::worlds::PLUGIN,
        crabitty_plugin_api::worlds::PLUGIN_EXT,
        crabitty_plugin_api::worlds::PLUGIN_EXT2,
        crabitty_plugin_api::worlds::PLUGIN_EXT3,
        crabitty_plugin_api::worlds::PLUGIN_EXT4,
        crabitty_plugin_api::worlds::PLUGIN_EXT6,
        crabitty_plugin_api::worlds::PLUGIN_EXT7,
        crabitty_plugin_api::worlds::PLUGIN_EXT8,
    ] {
        let p = link_problems(&bytes, &live_wit(), target);
        assert!(p.is_empty(), "against {target}: {p:#?}");
    }
    let Ok(DecodedWasm::Component(r, w)) = decode(&bytes) else {
        panic!("not a component")
    };
    // It uses no window call, so it imports none of the 1.2 interfaces.
    let imports: Vec<String> = named(&r, &r.worlds[w].imports)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for i in ["windows", "sessions2"] {
        assert!(!imports.iter().any(|x| x == i), "{i} imported: {imports:?}");
    }
    // It does export the 1.2 interface (the SDK's default) beside the
    // 1.1 ones.
    let exports: Vec<String> = named(&r, &r.worlds[w].exports)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for e in ["terminal2-guest", "windows-guest"] {
        assert!(
            exports.iter().any(|x| x == e),
            "{e} not exported: {exports:?}"
        );
    }
}

/// A component that calls the window interface links only where the
/// host serves it. (An older host refuses such a plugin earlier still:
/// its manifest names a capability that host does not know.)
#[test]
fn a_component_that_calls_windows_links_only_on_a_1_2_host() {
    let bytes = std::fs::read(
        crate_dir()
            .join("../plugin-testkit/fixtures")
            .join(WINDOWS_EXAMPLE),
    )
    .unwrap();
    for target in [
        crabitty_plugin_api::worlds::PLUGIN_EXT2,
        crabitty_plugin_api::worlds::PLUGIN_EXT3,
        crabitty_plugin_api::worlds::PLUGIN_EXT4,
        crabitty_plugin_api::worlds::PLUGIN_EXT6,
        crabitty_plugin_api::worlds::PLUGIN_EXT7,
        crabitty_plugin_api::worlds::PLUGIN_EXT8,
    ] {
        let p = link_problems(&bytes, &live_wit(), target);
        assert!(p.is_empty(), "against {target}: {p:#?}");
    }
    for target in [
        crabitty_plugin_api::worlds::PLUGIN,
        crabitty_plugin_api::worlds::PLUGIN_EXT,
    ] {
        let p = link_problems(&bytes, &live_wit(), target);
        assert!(
            p.iter().any(|x| x.starts_with("import windows:")),
            "against {target}: {p:#?}"
        );
    }
}

/// The checker sees a changed function, a removed interface and an unknown
/// export (against a copy of the live WIT changed in a temporary directory).
#[test]
fn the_checker_refuses_changes() {
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("component-compat");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    for e in std::fs::read_dir(live_wit()).unwrap().flatten() {
        let text = std::fs::read_to_string(e.path()).unwrap();
        let text = text
            .replace(
                "write: func(level: log-level, message: string);",
                "write: func(level: log-level, message: string, extra: u8);",
            )
            .replace("    export notify-channel;\n", "");
        std::fs::write(tmp.join(e.file_name()), text).unwrap();
    }
    let template = std::fs::read(crate_dir().join("tests/fixtures/sdk-1.1-template.wasm")).unwrap();
    let p = link_problems(&template, &tmp, crabitty_plugin_api::worlds::PLUGIN);
    assert!(
        p.iter()
            .any(|m| m.contains("import log: function write changed")),
        "{p:#?}"
    );
    assert!(
        p.iter()
            .any(|m| m.contains("export notify-channel: not an export")),
        "{p:#?}"
    );
}

/// Broken, a change of `ui2` (say, an icon added to its list, which breaks
/// the type check of every component that calls it) would pass every test,
/// since no other component here imports `ui2`.
#[test]
fn a_component_that_names_an_icon_links_on_1_7_and_newer_only() {
    use crabitty_plugin_api::worlds;
    let path = crate_dir().join("tests/fixtures/sdk-1.7-status-icon.wasm");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let Ok(DecodedWasm::Component(r, w)) = decode(&bytes) else {
        panic!("not a component")
    };
    let imports: Vec<String> = named(&r, &r.worlds[w].imports)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert!(imports.iter().any(|n| n == "ui2"), "{imports:?}");
    assert!(!imports.iter().any(|n| n == "ui3"), "{imports:?}");
    for target in [worlds::PLUGIN_EXT7, worlds::PLUGIN_EXT8] {
        let p = link_problems(&bytes, &live_wit(), target);
        assert!(p.is_empty(), "against {target}: {p:#?}");
    }
    let p = link_problems(&bytes, &live_wit(), worlds::PLUGIN_EXT6);
    assert!(
        p.iter().any(|x| x.starts_with("import ui2: not served")),
        "{p:?}"
    );
}
