//! The SDK's template plugin in the real host (spec 11.1, 13.2).

use hermitty_core::plugins::{PluginRequest, PluginState};
use hermitty_plugin_api::TrustLevel;
use hermitty_plugin_testkit::{Testkit, fixtures_dir};
use std::sync::atomic::Ordering;

fn template_manifest() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sdk/rust/template/plugin.toml"),
    )
    .unwrap()
}

#[test]
fn greet_notifies_through_the_core() {
    let mut kit = Testkit::load(fixtures_dir().join("hello.wasm"))
        .manifest(template_manifest())
        .grant("ui.notify")
        .start()
        .unwrap();
    assert_eq!(
        kit.state(),
        Some(PluginState::Idle),
        "on-demand: not active"
    );
    kit.run_action("greet", Some("tests"));
    let notes: Vec<_> = kit
        .requests()
        .into_iter()
        .filter_map(|r| match r {
            PluginRequest::Notify {
                plugin,
                title,
                body,
                ..
            } => Some((plugin, title, body)),
            _ => None,
        })
        .collect();
    assert_eq!(
        notes,
        [(
            "dev.example.hello".to_owned(),
            "Hello".to_owned(),
            "Hello, tests!".to_owned()
        )]
    );
    assert_eq!(kit.state(), Some(PluginState::Active));
    assert!(
        kit.log()
            .iter()
            .any(|l| l.contains("activated by onCommand:greet"))
    );
    assert_eq!(kit.fake.compiler.count.load(Ordering::SeqCst), 1);
    // Palette stub with the plugin's name as keyword.
    let c = kit.contributions();
    assert!(
        c.palette
            .iter()
            .any(|e| e.action.as_str() == "dev.example.hello.greet")
    );
}

#[test]
fn without_consent_the_notification_is_denied() {
    let mut kit = Testkit::load(fixtures_dir().join("hello.wasm"))
        .manifest(template_manifest())
        .start()
        .unwrap();
    kit.run_action("greet", None);
    assert!(
        !kit.requests()
            .iter()
            .any(|r| matches!(r, PluginRequest::Notify { .. }))
    );
    // The action's error comes back as a banner naming the denial (the
    // SDK's error text, `denied: <capability>`).
    assert!(kit.requests().iter().any(|r| matches!(
        r,
        PluginRequest::Problem { message, .. } if message.contains("denied: ui.notify")
    )));
    // Bundled: granted by the declaration.
    let mut kit = Testkit::load(fixtures_dir().join("hello.wasm"))
        .manifest(template_manifest())
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap();
    kit.run_action("greet", None);
    assert!(
        kit.requests()
            .iter()
            .any(|r| matches!(r, PluginRequest::Notify { .. }))
    );
}
