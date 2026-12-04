//! The Rust SDK's second example (`sdk/rust/examples/notes`) in the real
//! host: storage, status, list and form panels, the clipboard, palette
//! entries and settings, through the SDK's ergonomic layer. The component
//! is committed (`fixtures/notes.wasm`; rebuilt by `fixtures/build-sdk.sh`).

use crabitty_core::plugins::{PanelContent, PluginRequest, UiEvent};
use crabitty_plugin_testkit::{Testkit, fixtures_dir};

fn manifest() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sdk/rust/examples/notes/plugin.toml"),
    )
    .unwrap()
}

fn kit() -> Testkit {
    Testkit::load(fixtures_dir().join("notes.wasm"))
        .manifest(manifest())
        .grant_all()
        .setting("max_notes", "2")
        .start()
        .unwrap()
}

fn status(kit: &Testkit) -> Option<String> {
    kit.contributions()
        .status
        .iter()
        .find(|s| s.plugin == "dev.example.notes" && s.item == "count")
        .map(|s| s.text.clone())
}

#[test]
fn notes_example_uses_several_capabilities() {
    let mut kit = kit();
    // onStartupFinished in the idle band: active without any action.
    kit.wait_for("activation", |k| {
        k.log()
            .iter()
            .any(|l| l.contains("activated by onStartupFinished"))
    });
    assert_eq!(status(&kit), None, "no notes, no status");

    kit.run_action("add", Some("buy milk"));
    kit.wait_for("status", |k| status(k).as_deref() == Some("1 notes"));
    // A dynamic palette entry that copies the note.
    let c = kit.contributions();
    let entry = c
        .palette
        .iter()
        .find(|e| e.title.contains("Copy note: buy milk"))
        .expect("palette entry");
    assert_eq!(entry.action.to_string(), "dev.example.notes.copy:00000001");

    // The form panel adds the second note; the setting caps it at two.
    kit.run_action("add", None);
    let form = kit.wait_request("form panel", |r| match r {
        PluginRequest::ShowPanel(m) if m.panel == "add" => Some(m.content.clone()),
        _ => None,
    });
    assert!(matches!(form, PanelContent::Form { .. }), "{form:?}");
    kit.ui_event(UiEvent::Submitted {
        panel: "add".into(),
        button: "save".into(),
        values: vec![("text".into(), "call bob".into())],
    });
    kit.wait_for("status 2", |k| status(k).as_deref() == Some("2 notes"));
    kit.run_action("add", Some("third"));
    assert!(
        kit.requests().iter().any(|r| matches!(
            r,
            PluginRequest::Refused { message, .. } if message.contains("at most 2 notes")
        )),
        "{:#?}",
        kit.requests()
    );

    // The list panel and its "Copy" row action.
    kit.run_action("list", None);
    let rows = kit.wait_request("list panel", |r| match r {
        PluginRequest::ShowPanel(m) if m.panel == "notes" => match &m.content {
            PanelContent::List { rows, .. } => Some(rows.len()),
            _ => None,
        },
        _ => None,
    });
    assert_eq!(rows, 2);
    kit.ui_event(UiEvent::Row {
        panel: "notes".into(),
        row: "00000002".into(),
        action: "copy".into(),
    });
    kit.wait_request("clipboard", |r| match r {
        PluginRequest::SetClipboard(t) if t == "call bob" => Some(()),
        _ => None,
    });

    // Delete all: the status goes away.
    kit.run_action("clear", None);
    kit.wait_for("status hidden", |k| status(k).is_none());
}

#[test]
fn without_consent_the_status_is_denied_and_reported() {
    let mut kit = Testkit::load(fixtures_dir().join("notes.wasm"))
        .manifest(manifest())
        .start()
        .unwrap();
    kit.run_action("add", Some("x"));
    // ui.status, ui.panel and clipboard.write are "install" grants for an
    // unsigned plugin: without consent the first host call is denied and
    // the action's error names it in the SDK's text.
    kit.wait_request("problem", |r| match r {
        PluginRequest::Problem { message, .. } if message.contains("denied: ui.status") => Some(()),
        _ => None,
    });
}
