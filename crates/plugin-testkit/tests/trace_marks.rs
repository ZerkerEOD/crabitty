//! Plugin trace marks (plugins spec 13.1): `plugin_index_loaded`,
//! `plugin_runtime_ready` and `plugin_activated` (with its time) exist
//! only after `first_frame_presented`, in that order. Its own test binary:
//! tracing is process-wide.

use hermitty_core::trace;
use hermitty_plugin_api::TrustLevel;
use hermitty_plugin_testkit::{Testkit, fixtures_dir};

#[test]
fn plugin_marks_follow_the_first_frame() {
    let file = std::env::temp_dir().join(format!("plugin-trace-{}.jsonl", std::process::id()));
    trace::init(trace::TraceSink::File(file.clone()));
    trace::mark("main");
    trace::mark(trace::FIRST_FRAME_MARK);
    trace::finish();
    let mut kit = Testkit::load(fixtures_dir().join("hello.wasm"))
        .manifest(
            std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../sdk/rust/template/plugin.toml"),
            )
            .unwrap(),
        )
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap();
    kit.run_action("greet", None);
    drop(kit);
    let text = std::fs::read_to_string(&file).unwrap();
    let names: Vec<String> = text
        .lines()
        .filter(|l| l.contains(r#""kind":"mark""#))
        .filter_map(|l| {
            let at = l.find(r#""name":""#)? + 8;
            Some(l[at..].split('"').next()?.to_owned())
        })
        .collect();
    let pos = |n: &str| {
        names
            .iter()
            .position(|x| x == n)
            .unwrap_or_else(|| panic!("{n} missing: {names:?}"))
    };
    let ff = pos("first_frame_presented");
    let index = pos("plugin_index_loaded");
    let rt = pos("plugin_runtime_ready");
    let act = pos("plugin_activated");
    assert!(ff < index && index < rt && rt < act, "{names:?}");
    let line = text
        .lines()
        .find(|l| l.contains(r#""name":"plugin_activated""#))
        .unwrap();
    assert!(
        line.contains(r#""us":"#) && line.contains(r#""ms":"#),
        "{line}"
    );
    let _ = std::fs::remove_file(&file);
}
