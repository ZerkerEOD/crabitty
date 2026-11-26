//! Capability checks on every host call (plugins spec 6.3, 7.1, 7.2):
//! each capability class denied without consent and allowed with it, the
//! "never" cells, first-use prompts, and the capability-use log.

use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{Invocation, PluginBridge, PluginRequest, UiEvent};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_testkit::{FakePanes, Testkit, fixtures_dir};

fn manifest() -> String {
    std::fs::read_to_string(fixtures_dir().join("probe/plugin.toml")).unwrap()
}

fn kit(grant_all: bool, manifest: String) -> Testkit {
    let mut b = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest)
        .pane(FakePanes::pane(1, "shell"), &["one", "two", "three"])
        .pane(FakePanes::pane(2, "other"), &["x"])
        .respond("https://api.example.com:443/x", 200, b"pong", &[]);
    if grant_all {
        b = b.grant_all();
    }
    b.start().unwrap()
}

/// (action, argument, capability named in the denial)
const CLASSES: &[(&str, Option<&str>, &str)] = &[
    ("notify", None, "ui.notify"),
    ("status", None, "ui.status"),
    ("panel", None, "ui.panel"),
    ("prompt", None, "ui.prompt"),
    ("choose-file", None, "ui.file-dialog"),
    ("clip-write", None, "clipboard.write"),
    ("list-panes", None, "terminal.info"),
    ("pane", Some("1"), "terminal.info"),
    ("focus", Some("1"), "terminal.info"),
    ("read-rows", Some("1"), "scrollback.read"),
    ("send-text", Some("1"), "pty.write:any"),
    ("open-argv", Some("ssh"), "pane.open:ssh"),
    ("set-profiles", Some("ssh"), "profiles"),
    ("subscribe", Some("commands"), "terminal.commands"),
    ("subscribe", Some("output"), "scrollback.read"),
    ("subscribe", Some("bell"), "terminal.info"),
    ("secret-get", None, "secrets"),
    ("fetch", None, "net"),
];

#[test]
fn every_capability_class_is_denied_without_consent() {
    let mut k = kit(false, manifest());
    for (action, arg, cap) in CLASSES {
        k.run_action(action, *arg);
        let r = k.last_result(action);
        assert_eq!(r, format!("err Error::Denied({cap:?})"), "{action} {arg:?}");
    }
    // Nothing reached the UI and nothing was logged as used.
    assert!(!k.requests().iter().any(|r| matches!(
        r,
        PluginRequest::Notify { .. }
            | PluginRequest::ShowPanel(_)
            | PluginRequest::SetClipboard(_)
            | PluginRequest::SendText { .. }
            | PluginRequest::OpenPane { .. }
    )));
    assert!(k.capability_uses().is_empty(), "{:?}", k.capability_uses());
    // Calls that need no capability still work.
    k.run_action("kv", None);
    assert_eq!(k.last_result("kv-set"), "ok ()");
    k.run_action("settings", None);
    assert_eq!(k.last_result("settings"), "ok [\"label=\\\"Failed\\\"\"]");
}

#[test]
fn granted_capabilities_work_and_are_logged() {
    let mut k = kit(true, manifest());
    k.run_action("notify", None);
    assert_eq!(k.last_result("notify"), "ok ()");
    k.run_action("list-panes", None);
    assert_eq!(k.last_result("list-panes"), "ok 2");
    k.run_action("pane", Some("2"));
    assert_eq!(k.last_result("pane"), "ok \"other\"");
    k.run_action("pane", Some("9"));
    assert_eq!(k.last_result("pane"), "err Error::Gone");
    k.run_action("read-rows", Some("1"));
    assert_eq!(
        k.last_result("read-rows"),
        "ok [\"one\", \"two\", \"three\"]"
    );
    k.run_action("read-many", Some("1"));
    assert!(k.last_result("read-many").starts_with("err Error::Invalid"));
    k.run_action("secret-set", None);
    k.run_action("secret-get", None);
    assert_eq!(k.last_result("secret-get"), "ok Some(\"s3cret\")");
    // Stored under the plugin's own keychain namespace.
    let stored: Vec<_> = k.fake.secrets.0.lock().unwrap().keys().cloned().collect();
    assert_eq!(stored.len(), 1);
    assert!(
        stored[0].0.ends_with(".plugin.dev.test.probe"),
        "{stored:?}"
    );
    k.run_action("fetch", None);
    assert_eq!(k.last_result("fetch"), "ok (200, \"pong\")");
    k.run_action("fetch", Some("https://other.example.com/x"));
    assert!(k.last_result("fetch").starts_with("err Error::Denied"));
    k.run_action("clip-write", None);
    assert!(
        k.requests()
            .contains(&PluginRequest::SetClipboard("copied".into()))
    );
    let uses = k.capability_uses();
    for cap in [
        "ui.notify",
        "terminal.info",
        "scrollback.read",
        "secrets",
        "net",
        "clipboard.write",
    ] {
        assert!(
            uses.iter().any(|(c, _)| c == cap),
            "{cap} not logged: {uses:?}"
        );
    }
    assert!(uses.contains(&("net".into(), "https://api.example.com:443".into())));
    // High-risk use lights the indicator.
    k.wait_for("the indicator", |k| {
        k.contributions()
            .plugins
            .iter()
            .any(|p| p.id == "dev.test.probe" && p.high_risk_active)
    });
}

#[test]
fn pty_write_is_limited_to_own_panes_and_any_is_never_for_untrusted() {
    // `pty.write` (own panes): another pane is refused.
    let mut k = kit(true, manifest());
    k.run_action("send-text", Some("1"));
    assert_eq!(
        k.last_result("send-text"),
        "err Error::Denied(\"pty.write:any\")"
    );
    // A pane it opened is its own.
    k.start_action("open-argv", Some("ssh"), Invocation::default());
    let token = k.wait_request("an open request", |r| match r {
        PluginRequest::OpenPane { token, argv, .. } => {
            assert_eq!(
                argv.as_deref(),
                Some(&["ssh".to_owned(), "--".into(), "host".into()][..])
            );
            Some(*token)
        }
        _ => None,
    });
    k.fake
        .panes
        .panes
        .lock()
        .unwrap()
        .push(FakePanes::pane(7, "ssh"));
    PluginBridge::pane_opened(k.host(), "dev.test.probe", token, Ok(PaneId(7)));
    k.wait_idle();
    assert_eq!(k.last_result("open-argv"), "ok 7");
    k.run_action("send-text", Some("7"));
    assert_eq!(k.last_result("send-text"), "ok ()");
    assert!(k.requests().contains(&PluginRequest::SendText {
        plugin: "dev.test.probe".into(),
        pane: PaneId(7),
        text: "echo hi\n".into(),
        paste: false,
        reply: None,
    }));
    // Executables not on the list.
    k.run_action("open-argv", Some("sh"));
    assert_eq!(
        k.last_result("open-argv"),
        "err Error::Denied(\"pane.open:sh\")"
    );
    k.run_action("set-profiles", Some("bash"));
    assert_eq!(
        k.last_result("set-profiles"),
        "err Error::Denied(\"pane.open:bash\")"
    );

    // `pty.write:any` is "never" for unsigned plugins, even with consent.
    let any = manifest().replace("\"pty.write\"", "\"pty.write:any\"");
    let mut k = kit(true, any.clone());
    k.run_action("send-text", Some("1"));
    assert_eq!(
        k.last_result("send-text"),
        "err Error::Denied(\"pty.write:any\")"
    );
    // Bundled: declared.
    let mut k = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(any)
        .trust(TrustLevel::Bundled)
        .pane(FakePanes::pane(1, "shell"), &[])
        .start()
        .unwrap();
    k.run_action("send-text", Some("1"));
    assert_eq!(k.last_result("send-text"), "ok ()");
}

#[test]
fn undeclared_capabilities_are_never_granted() {
    let without = manifest().replace("  \"secrets\",\n", "");
    assert!(!without.contains("secrets"));
    let mut k = kit(true, without);
    k.run_action("secret-get", None);
    assert_eq!(
        k.last_result("secret-get"),
        "err Error::Denied(\"secrets\")"
    );
}

#[test]
fn clipboard_read_asks_at_first_use_each_session() {
    let mut k = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest())
        .grant_all()
        .clipboard("from the clipboard")
        .start()
        .unwrap();
    k.start_action("clip-read", None, Invocation::default());
    let prompt = k.wait_request("the first-use prompt", |r| match r {
        PluginRequest::Confirm {
            prompt, request, ..
        } if request.title.contains("read the clipboard") => Some(*prompt),
        _ => None,
    });
    k.ui_event(UiEvent::Confirmed(prompt, false));
    assert_eq!(
        k.last_result("clip-read"),
        "err Error::Denied(\"clipboard.read\")"
    );
    // Answered for the session: no second prompt.
    k.take_requests();
    k.run_action("clip-read", None);
    assert_eq!(
        k.last_result("clip-read"),
        "err Error::Denied(\"clipboard.read\")"
    );
    assert!(
        !k.requests()
            .iter()
            .any(|r| matches!(r, PluginRequest::Confirm { .. }))
    );

    // Allowed.
    let mut k = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest())
        .clipboard("from the clipboard")
        .start()
        .unwrap();
    k.start_action("clip-read", None, Invocation::default());
    let prompt = k.wait_request("the first-use prompt", |r| match r {
        PluginRequest::Confirm { prompt, .. } => Some(*prompt),
        _ => None,
    });
    k.ui_event(UiEvent::Confirmed(prompt, true));
    assert_eq!(k.last_result("clip-read"), "ok \"from the clipboard\"");
}

#[test]
fn declared_ui_elements_only() {
    let mut k = kit(true, manifest());
    k.run_action("status-undeclared", None);
    assert!(
        k.last_result("status-undeclared")
            .starts_with("err Error::Invalid")
    );
    k.run_action("panel-undeclared", None);
    assert!(
        k.last_result("panel-undeclared")
            .starts_with("err Error::Invalid")
    );
    k.run_action("palette-foreign", None);
    assert!(
        k.last_result("palette-foreign")
            .starts_with("err Error::Invalid")
    );
}
