//! The GUI's compile path end to end (plugins spec 4.3): the host's
//! `ToolCompiler` runs this package's binary as a subprocess, the host
//! seals the artefact and loads it into a runtime-only engine; `gc`
//! removes what the index no longer names.

use std::path::{Path, PathBuf};
use std::process::Command;

use crabitty_plugin_host::aot::{AotCache, AotKey, sha256};
use crabitty_plugin_host::runtime::{engine_config, fingerprint};
use crabitty_plugin_host::seams::{Compiler, ToolCompiler};

/// The tool Cargo built for this package's integration tests.
fn tool() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().and_then(Path::parent).unwrap();
    dir.join(format!(
        "{}{}",
        crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

#[test]
fn subprocess_compile_seal_load_and_gc() {
    let hello = Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-testkit/fixtures/hello.wasm");
    let root = std::env::temp_dir().join(format!("tool-subprocess-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let aot_dir = root.join("plugins/aot");
    std::fs::create_dir_all(&aot_dir).unwrap();
    let cache = AotCache::new(&aot_dir);
    let bytes = std::fs::read(&hello).unwrap();
    let key = AotKey {
        component: sha256(&bytes),
        fingerprint: fingerprint(),
    };
    let compiler = ToolCompiler { tool: tool() };
    compiler.compile(&hello, &cache.artefact(&key)).unwrap();
    cache.seal(&key).unwrap();
    let engine = wasmtime::Engine::new(&engine_config()).unwrap();
    cache
        .load(&engine, &key)
        .expect("the host loads the tool's artefact");
    assert!(
        compiler
            .compile(&root.join("missing.wasm"), &root.join("x.cwasm"))
            .is_err()
    );

    // gc: without an index nothing is removed.
    let gc = |root: &Path| {
        Command::new(tool())
            .arg("gc")
            .arg("--cache")
            .arg(root)
            .output()
            .unwrap()
    };
    assert!(!gc(&root).status.success());
    assert!(cache.artefact(&key).exists());
    // An index that does not name the component: its artefact goes.
    let layout = crabitty_plugin_package::store::Layout {
        data: root.join("d"),
        state: root.join("s"),
        cache: root.clone(),
        config: root.join("c"),
        bundled: None,
    };
    crabitty_plugin_host::indexio::write(
        &layout,
        &crabitty_plugin_api::index::ManifestIndex::default(),
    )
    .unwrap();
    let out = gc(&root);
    assert!(out.status.success(), "{out:?}");
    assert!(!cache.artefact(&key).exists());
    let _ = std::fs::remove_dir_all(&root);
}
