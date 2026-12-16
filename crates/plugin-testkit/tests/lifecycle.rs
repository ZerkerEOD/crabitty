//! Lifecycle (plugins spec 4.1 to 4.4, 4.7 to 4.9, 6.6): the AOT cache and
//! its integrity check, priority bands, queueing while activating, live
//! enable and disable, developer-mode reload, availability rules, timers,
//! prompts, panels, file dialogs and dynamic contributions.

use std::sync::atomic::Ordering;
use std::time::Duration;

use crabitty_core::plugins::{Invocation, PluginRequest, PluginState, UiEvent};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_testkit::{Testkit, fixtures_dir};

fn manifest() -> String {
    std::fs::read_to_string(fixtures_dir().join("probe/plugin.toml")).unwrap()
}

fn probe_with(manifest: String) -> Testkit {
    Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest)
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap()
}

#[test]
fn the_aot_cache_is_reused_and_a_tampered_artefact_is_recompiled() {
    let root = std::env::temp_dir().join(format!("testkit-aot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    {
        let mut kit = Testkit::load(fixtures_dir().join("probe.wasm"))
            .manifest(manifest())
            .trust(TrustLevel::Bundled)
            .root(&root)
            .start()
            .unwrap();
        kit.run_action("echo", None);
        assert_eq!(kit.fake.compiler.count.load(Ordering::SeqCst), 1);
    }
    let aot = root.join("cache/plugins/aot");
    let artefact = std::fs::read_dir(&aot)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "cwasm"))
        .expect("an artefact");
    // Same component, same engine: loaded from the cache, no compiler.
    {
        let mut kit = Testkit::load(fixtures_dir().join("probe.wasm"))
            .manifest(manifest())
            .trust(TrustLevel::Bundled)
            .root(&root)
            .start()
            .unwrap();
        kit.run_action("echo", None);
        assert_eq!(kit.fake.compiler.count.load(Ordering::SeqCst), 0);
        assert!(kit.last_result("echo").starts_with("arg=None"));
    }
    // A planted artefact (same size, one byte changed) is refused, removed
    // and compiled again; the plugin still runs.
    let mut bytes = std::fs::read(&artefact).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&artefact, bytes).unwrap();
    {
        let mut kit = Testkit::load(fixtures_dir().join("probe.wasm"))
            .manifest(manifest())
            .trust(TrustLevel::Bundled)
            .root(&root)
            .start()
            .unwrap();
        kit.run_action("echo", None);
        assert_eq!(kit.fake.compiler.count.load(Ordering::SeqCst), 1);
        assert!(kit.last_result("echo").starts_with("arg=None"));
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_component_changed_after_install_does_not_run() {
    let root = std::env::temp_dir().join(format!("testkit-changed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut kit = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest())
        .trust(TrustLevel::Bundled)
        .root(&root)
        .start()
        .unwrap();
    // Swap the installed component for another one (the index records
    // the hash of the verified package).
    let dir = kit
        .layout()
        .version_dir(&kit.manifest().id, &kit.manifest().version);
    std::fs::copy(fixtures_dir().join("hello.wasm"), dir.join("probe.wasm")).unwrap();
    kit.run_action("echo", None);
    let p = kit.wait_request("a problem", |r| match r {
        PluginRequest::Problem { message, .. } => Some(message.clone()),
        _ => None,
    });
    assert!(p.contains("changed since it was installed"), "{p}");
    drop(kit);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn startup_bands() {
    let m = manifest().replace(
        "activation = [\"onCommand:echo\"]",
        "activation = [\"onStartupFinished\"]\npriority = \"post-first-frame\"",
    );
    let mut kit = probe_with(m);
    kit.wait_for("activation at start", |k| {
        k.state() == Some(PluginState::Active)
    });
    assert!(
        kit.log()
            .iter()
            .any(|l| l.contains("ACTIVATE reason=onStartupFinished"))
    );
    let m = manifest().replace(
        "activation = [\"onCommand:echo\"]",
        "activation = [\"onStartupFinished\"]\npriority = \"idle\"",
    );
    let mut kit = probe_with(m);
    kit.wait_for("activation in the idle band", |k| {
        k.state() == Some(PluginState::Active)
    });
    // On demand: never at start.
    let m = manifest().replace(
        "activation = [\"onCommand:echo\"]",
        "activation = [\"onStartupFinished\"]\npriority = \"on-demand\"",
    );
    let kit = probe_with(m);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(kit.state(), Some(PluginState::Idle));
}

#[test]
fn calls_queue_while_activating_and_run_in_order() {
    let mut kit = probe_with(manifest());
    for i in 0..10 {
        kit.start_action("echo", Some(&format!("n{i}")), Invocation::default());
    }
    kit.wait_idle();
    let r = kit.results("echo");
    let expected: Vec<String> = (0..10)
        .map(|i| format!("arg=Some(\"n{i}\") window=None pane=None"))
        .collect();
    assert_eq!(r, expected);
    // One activation.
    assert_eq!(
        kit.log().iter().filter(|l| l.contains("ACTIVATE")).count(),
        1
    );
}

/// Broken, a plugin built for an older world (the committed probe, which
/// never calls `ui2.set-status-icon`) would show anything but its words on
/// a host that serves API 1.7: an icon or a short text it never chose.
#[test]
fn an_older_plugins_status_has_no_icon() {
    let mut kit = probe_with(manifest());
    kit.run_action("status", Some("on"));
    kit.wait_for("the status segment", |k| {
        k.contributions()
            .status
            .iter()
            .any(|s| s.plugin == "dev.test.probe")
    });
    let c = kit.contributions();
    let s = c
        .status
        .iter()
        .find(|s| s.plugin == "dev.test.probe")
        .unwrap();
    assert_eq!((s.item.as_str(), s.text.as_str()), ("count", "on"));
    assert_eq!((s.icon, s.short.as_deref()), (None, None));
}

#[test]
fn live_disable_and_enable() {
    let mut kit = probe_with(manifest());
    kit.run_action("panel", None);
    assert!(
        kit.requests()
            .iter()
            .any(|r| matches!(r, PluginRequest::ShowPanel(_)))
    );
    kit.run_action("status", Some("on"));
    kit.wait_for("the status segment", |k| {
        !k.contributions().status.is_empty()
    });
    let c = kit.contributions();
    assert!(
        c.palette
            .iter()
            .any(|e| e.action.as_str() == "dev.test.probe.echo")
    );
    assert!(c.keybinds.iter().any(|(k, _)| k == "ctrl+alt+e"));

    kit.set_enabled(false);
    kit.wait_for("deactivation", |k| {
        k.log().iter().any(|l| l.contains("DEACTIVATE"))
    });
    let c = kit.contributions();
    assert!(c.palette.is_empty() && c.keybinds.is_empty() && c.status.is_empty());
    assert_eq!(kit.state(), Some(PluginState::Disabled));
    assert!(kit.requests().iter().any(|r| matches!(
        r,
        PluginRequest::ClosePanel { panel, .. } if panel == "main"
    )));
    // A disabled plugin's actions are refused at once.
    let action = crabitty_config::ActionRef::parse("dev.test.probe.echo").unwrap();
    use crabitty_core::plugins::PluginBridge as _;
    assert!(
        kit.host()
            .run_action(&action, Invocation::default())
            .is_err()
    );

    kit.set_enabled(true);
    let c = kit.contributions();
    assert!(
        c.palette
            .iter()
            .any(|e| e.action.as_str() == "dev.test.probe.echo")
    );
    kit.run_action("echo", Some("again"));
    assert_eq!(
        kit.last_result("echo"),
        "arg=Some(\"again\") window=None pane=None"
    );
}

#[test]
fn developer_reload_hands_over_saved_state() {
    let dir = std::env::temp_dir().join(format!("testkit-dev-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.toml"), manifest()).unwrap();
    std::fs::copy(fixtures_dir().join("probe.wasm"), dir.join("probe.wasm")).unwrap();
    // The harness's own plugin is the template; the dev plugin is added.
    let mut kit = Testkit::load(fixtures_dir().join("hello.wasm"))
        .manifest(
            std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../sdk/rust/template/plugin.toml"),
            )
            .unwrap(),
        )
        .config(|c| c.developer_mode = true)
        .start()
        .unwrap();
    let id = kit.host().add_dev(dir.clone()).unwrap();
    assert_eq!(id, "dev.test.probe");
    let action = crabitty_config::ActionRef::parse("dev.test.probe.echo:first").unwrap();
    use crabitty_core::plugins::PluginBridge as _;
    kit.host()
        .run_action(&action, Invocation::default())
        .unwrap();
    kit.wait_idle();
    let log = kit.host().plugin_log("dev.test.probe");
    assert!(
        log.iter()
            .any(|l| l.contains("RESULT echo arg=Some(\"first\")"))
    );
    kit.host().reload("dev.test.probe");
    let mut restored = false;
    for _ in 0..2000 {
        let log = kit.host().plugin_log("dev.test.probe");
        if log
            .iter()
            .any(|l| l.contains("restored=Some(\"saved-by-probe\")"))
        {
            restored = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(restored, "{:#?}", kit.host().plugin_log("dev.test.probe"));
    let summary = kit
        .contributions()
        .plugins
        .iter()
        .find(|p| p.id == "dev.test.probe")
        .cloned()
        .unwrap();
    assert!(summary.untrusted);
    drop(kit);
    // Without developer mode: refused.
    let mut kit = Testkit::load(fixtures_dir().join("hello.wasm"))
        .manifest(
            std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../sdk/rust/template/plugin.toml"),
            )
            .unwrap(),
        )
        .start()
        .unwrap();
    assert!(kit.host().add_dev(dir.clone()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unavailable_plugins_say_why() {
    let cases = [
        (
            manifest().replace("api = \"1.0.0-draft.1\"", "api = \"2.0\""),
            TrustLevel::Bundled,
            "needs plugin API",
        ),
        (
            manifest().replace(
                "[entry]",
                "[depends]\n\"dev.test.missing\" = \"^1\"\n\n[entry]",
            ),
            TrustLevel::Bundled,
            "needs dev.test.missing",
        ),
    ];
    for (m, trust, why) in cases {
        let kit = Testkit::load(fixtures_dir().join("probe.wasm"))
            .manifest(m)
            .trust(trust)
            .start()
            .unwrap();
        match kit.state() {
            Some(PluginState::Unavailable(r)) => assert!(r.contains(why), "{r}"),
            other => panic!("{other:?}"),
        }
        assert!(kit.contributions().palette.is_empty());
    }
    let kit = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest())
        .config(|c| c.allow_untrusted = false)
        .start()
        .unwrap();
    assert!(matches!(kit.state(), Some(PluginState::Unavailable(_))));
}

#[test]
fn timers_fire_and_stop_with_the_instance() {
    let mut kit = probe_with(manifest());
    kit.run_action("timer", Some("repeat"));
    assert!(kit.last_result("timer").starts_with("ok "));
    kit.wait_for("three ticks", |k| {
        k.log().iter().filter(|l| l.contains("TIMER")).count() >= 3
    });
    kit.set_enabled(false);
    let n = kit.log().iter().filter(|l| l.contains("TIMER")).count();
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(kit.log().iter().filter(|l| l.contains("TIMER")).count(), n);
}

#[test]
fn prompts_panels_and_file_dialogs_round_trip() {
    let mut kit = probe_with(manifest());
    kit.run_action("prompt", None);
    let id = kit.wait_request("a confirm", |r| match r {
        PluginRequest::Confirm { prompt, .. } => Some(*prompt),
        _ => None,
    });
    kit.ui_event(UiEvent::Confirmed(id, true));
    assert!(
        kit.log()
            .iter()
            .any(|l| l.contains(&format!("Confirmed(({id}, true))")))
    );
    // A second answer to the same prompt is ignored.
    kit.ui_event(UiEvent::Confirmed(id, false));
    assert_eq!(
        kit.log()
            .iter()
            .filter(|l| l.contains("Confirmed(("))
            .count(),
        1
    );
    // Opening another prompt in the same window cancels the first.
    kit.run_action("pick", None);
    let first = kit.wait_request("a pick", |r| match r {
        PluginRequest::Pick { prompt, .. } => Some(*prompt),
        _ => None,
    });
    kit.take_requests();
    kit.run_action("pick", None);
    kit.wait_for("the first cancelled", |k| {
        k.log()
            .iter()
            .any(|l| l.contains(&format!("Cancelled({first})")))
    });
    // Panel events reach the plugin only for its open panels.
    kit.run_action("panel", None);
    kit.ui_event(UiEvent::Button {
        panel: "main".into(),
        button: "ok".into(),
    });
    kit.ui_event(UiEvent::Button {
        panel: "other".into(),
        button: "ok".into(),
    });
    let log = kit.log();
    assert!(log.iter().any(|l| l.contains("Button((\"main\", \"ok\"))")));
    assert!(!log.iter().any(|l| l.contains("\"other\"")));
    // File dialog: the answer becomes a handle the plugin can read.
    let file = std::env::temp_dir().join(format!("testkit-file-{}", std::process::id()));
    std::fs::write(&file, b"12345").unwrap();
    kit.run_action("choose-file", None);
    let id = kit.wait_request("a file dialog", |r| match r {
        PluginRequest::ChooseFile { prompt, .. } => Some(*prompt),
        _ => None,
    });
    kit.ui_event(UiEvent::FileChosen(id, file.clone()));
    let line = kit
        .log()
        .into_iter()
        .find(|l| l.contains("FileChosen(("))
        .unwrap();
    let handle: u64 = line
        .rsplit(", ")
        .next()
        .unwrap()
        .trim_end_matches("))")
        .parse()
        .unwrap();
    kit.run_action("files-read", Some(&handle.to_string()));
    assert_eq!(kit.last_result("files-read"), "ok 5");
    kit.run_action("files-read", Some("999999"));
    assert_eq!(kit.last_result("files-read"), "err Error::Gone");
    let _ = std::fs::remove_file(&file);
}

#[test]
fn dynamic_palette_entries_and_profiles() {
    let mut kit = probe_with(manifest());
    kit.run_action("palette", None);
    kit.run_action("set-profiles", Some("ssh"));
    kit.wait_for("dynamic contributions", |k| {
        let c = k.contributions();
        c.palette
            .iter()
            .any(|e| e.action.as_str() == "dev.test.probe.echo:dyn")
            && c.profiles.iter().any(|p| p.id == "dev.test.probe/box")
    });
    let c = kit.contributions();
    let p = c
        .profiles
        .iter()
        .find(|p| p.id == "dev.test.probe/box")
        .unwrap();
    assert_eq!(p.title, "Probe: box");
    assert_eq!(p.argv, ["ssh", "--", "box"]);
    // Cached in the index for the next session.
    kit.shutdown();
    let idx = crabitty_plugin_api::index::ManifestIndex::read(&kit.layout().index_file()).unwrap();
    let e = idx.get("dev.test.probe").unwrap();
    assert_eq!(e.palette.len(), 1);
    assert_eq!(e.profiles.len(), 1);
}

#[test]
fn settings_have_defaults_and_user_values() {
    let mut kit = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest())
        .setting("label", "\"Broken\"")
        .start()
        .unwrap();
    kit.run_action("settings", None);
    assert_eq!(kit.last_result("settings"), "ok [\"label=\\\"Broken\\\"\"]");
}

#[test]
fn configured_tables_reach_settings_and_are_checked() {
    use crabitty_core::plugins::{PluginBridge, PluginTable, PluginValue, PluginsConfig};
    let mut kit = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest(manifest())
        .start()
        .unwrap();
    // The core's `configure` (after start and every reload) carries the
    // `[plugin."<id>"]` tables; the value of the declared type is used.
    let mut config = PluginsConfig::default();
    let mut table = PluginTable::default();
    table
        .0
        .insert("label".into(), PluginValue::String("Mine".into()));
    config.tables.insert("dev.test.probe".into(), table);
    kit.host().configure(&config);
    kit.run_action("settings", None);
    assert_eq!(kit.last_result("settings"), "ok [\"label=\\\"Mine\\\"\"]");
    // A value of the wrong type falls back to the default and is reported
    // in the plugin's log.
    let mut table = PluginTable::default();
    table.0.insert("label".into(), PluginValue::Integer(3));
    config.tables.insert("dev.test.probe".into(), table);
    kit.host().configure(&config);
    kit.run_action("settings", None);
    assert_eq!(kit.last_result("settings"), "ok [\"label=\\\"Failed\\\"\"]");
    assert!(kit.log().iter().any(|l| l.contains("does not fit")));
}

#[test]
fn shutdown_deactivates() {
    let mut kit = probe_with(manifest());
    kit.run_action("echo", None);
    kit.shutdown();
    assert!(kit.log().iter().any(|l| l.contains("DEACTIVATE")));
}

/// `onUri:<scheme>` (spec 4.2): a link activates the plugin and reaches its
/// `links.on-uri`; an error it returns is a banner.
#[test]
fn uri_links_reach_on_uri_and_an_error_is_a_banner() {
    let m = manifest().replace(
        "activation = [\"onCommand:echo\"]",
        "activation = [\"onCommand:echo\", \"onUri:plugtest\"]",
    );
    let mut kit = probe_with(m);
    kit.core_event(crabitty_core::plugins::CoreEvent::UriOpened(
        "plugtest://h/x".into(),
    ));
    kit.wait_for("the link", |k| {
        k.log().iter().any(|l| l.contains("URI plugtest://h/x"))
    });
    // The plugin logs the link from inside its activation: the host calls
    // it active a moment after that line.
    kit.wait_for("the plugin is active", |k| {
        k.state() == Some(PluginState::Active)
    });
    kit.take_requests();
    kit.core_event(crabitty_core::plugins::CoreEvent::UriOpened(
        "plugtest://fail".into(),
    ));
    kit.wait_request("the banner", |r| match r {
        PluginRequest::Refused { message, .. }
            if message.starts_with("The link did not open: ") =>
        {
            Some(())
        }
        _ => None,
    });
}

/// `onUri:<scheme>` (spec 4.2): the scheme is published for the link
/// policy; a link activates the plugin; a component without the optional
/// `links` export (built before the export existed:
/// `fixtures/probe-without-links.wasm`) is activated and the link is noted
/// in its log.
#[test]
fn uri_links_activate_and_a_missing_export_is_harmless() {
    let m = manifest().replace(
        "activation = [\"onCommand:echo\"]",
        "activation = [\"onCommand:echo\", \"onUri:plugtest\", \"onUri:https\"]",
    );
    let mut kit = Testkit::load(fixtures_dir().join("probe-without-links.wasm"))
        .manifest(m)
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap();
    // Built-in schemes are never taken over.
    assert_eq!(kit.contributions().uri_schemes, ["plugtest"]);
    assert_eq!(kit.state(), Some(PluginState::Idle));
    kit.core_event(crabitty_core::plugins::CoreEvent::UriOpened(
        "plugtest://h/x".into(),
    ));
    kit.wait_for("activation", |k| k.state() == Some(PluginState::Active));
    kit.wait_idle();
    kit.wait_for("the note", |k| {
        k.log()
            .iter()
            .any(|l| l.contains("does not export links.on-uri"))
    });
    // A scheme it did not register does nothing.
    kit.take_requests();
    kit.core_event(crabitty_core::plugins::CoreEvent::UriOpened(
        "other://h/x".into(),
    ));
    kit.wait_idle();
    assert!(!kit.take_requests().iter().any(|r| matches!(
        r,
        PluginRequest::Problem { .. } | PluginRequest::Refused { .. }
    )));
}

/// A compile on a cache miss that takes longer than 300 ms shows
/// "Starting <plugin>…" in the status area until it is done (spec 4.3).
#[test]
fn a_slow_compile_shows_the_starting_status() {
    let mut kit = probe_with(manifest());
    kit.fake.compiler.delay_ms.store(900, Ordering::SeqCst);
    let starting = |k: &Testkit| {
        k.contributions().status.iter().any(|s| {
            s.item == "host:starting"
                && s.text.starts_with("Starting ")
                && s.text.ends_with('\u{2026}')
        })
    };
    assert!(!starting(&kit));
    kit.start_action("echo", None, Invocation::default());
    kit.wait_for("the starting status", |k| starting(k));
    kit.wait_idle();
    kit.wait_for("the status to go", |k| !starting(k));
    assert!(kit.last_result("echo").starts_with("arg=None"));
}
