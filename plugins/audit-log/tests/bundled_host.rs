//! The audit log as a bundled service plugin in the real plugin host
//! (`docs/specs/plugins.md` 8.6, 12.2, 12.3): the test kit's
//! `load_service` installs the workspace's `audit-log` binary with the
//! shipped manifest at trust level Bundled; the host activates it in its
//! band through the real `sandbox-exec` launcher; command records pushed
//! into the core's command log (the audit seam a pane's shell integration
//! feeds) reach it through the host's real event stream; its host calls
//! (keychain, settings, status, panels, file dialog, files) run through the
//! component host's implementations. Nothing answers in the host's place.
//!
//! The keychain is the test kit's in-memory store, or a store that refuses
//! every call (no keychain). Everything lives under the test kit's
//! temporary root. Needs the workspace binaries (`just test` builds them).

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crabitty_core::events::CommandRecord;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::{PanelContent, PluginRequest, PluginState, UiEvent};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_audit_log::chain;
use crabitty_plugin_audit_log::keys::KEY_NAME;
use crabitty_plugin_audit_log::okey::KEY_NAME as OUTPUT_KEY_NAME;
use crabitty_plugin_audit_log::verify::{self, Mode, Options};
use crabitty_plugin_host::seams::SecretStore;
use crabitty_plugin_testkit::{FakePanes, Testkit};

// The in-memory keychain is read directly (its map) below.

const MANIFEST: &str = include_str!("../plugin.toml");
const ID: &str = "io.zerkersec.audit-log";
const SECRET: &str = "ghp_E2Esecret0123456789abcdefghijklmnopqr";

/// A keychain that is not there.
struct NoKeychain;

impl SecretStore for NoKeychain {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Err("no keychain is available: test".into())
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err("no keychain is available: test".into())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err("no keychain is available: test".into())
    }
}

fn start(root: &Path, secrets: Option<Arc<dyn SecretStore>>) -> Testkit {
    assert!(
        crabitty_plugin_testkit::default_tool().is_some(),
        "the plugin tool is missing: build the workspace binaries first"
    );
    let mut b = Testkit::load_service(env!("CARGO_BIN_EXE_audit-log"))
        .manifest(MANIFEST)
        .trust(TrustLevel::Bundled)
        .grant_all()
        .root(root)
        .pane(FakePanes::pane(1, "bash"), &[])
        .setting("redact_patterns", r#"["internal-[0-9]{4}"]"#);
    if let Some(s) = secrets {
        b = b.secrets(s);
    }
    let mut kit = b.start().expect("the host starts");
    kit.wait_for("activation", |k| k.state() == Some(PluginState::Active));
    kit
}

fn root(tag: &str) -> PathBuf {
    let r = std::env::temp_dir().join(format!("audit-host-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&r);
    r
}

fn command(line: &str, exit: i32) -> CommandRecord {
    let now = Instant::now();
    CommandRecord {
        window: WindowId(1),
        tab: TabId(1),
        pane: PaneId(1),
        input_started: None,
        output_started: Some(now),
        finished: now,
        duration: Some(Duration::from_millis(100)),
        finished_at: SystemTime::now(),
        exit_code: Some(exit),
        cwd: Some("file://web1/home/u".into()),
        command: Some(line.into()),
        facts: Default::default(),
        outcome: Default::default(),
    }
}

/// One command as the core reports it when a pane's shell integration
/// marks it: its start and its end as capture events (API 1.3), and the
/// finished record of the 1.0 command log.
fn log_command(kit: &Testkit, line: &str, exit: i32) {
    use crabitty_core::plugins::{CaptureEvent, CommandStart};
    let log = &kit.fake.commands;
    let mut r = command(line, exit);
    r.facts.capture = log.next_capture();
    r.facts.cmd = log.next_cmd(r.pane);
    r.facts.host = Some("web1".into());
    r.cwd = Some("/home/u".into());
    let start = CommandStart {
        window: r.window,
        tab: r.tab,
        pane: r.pane,
        command_line: r.command.clone(),
        cwd: r.cwd.clone(),
        started_at: SystemTime::now(),
        facts: r.facts.clone(),
    };
    log.push_capture(CaptureEvent::Begin(Box::new(start)));
    log.push_capture(CaptureEvent::End(Box::new(r.clone())));
    log.push(r);
}

fn data_dir(kit: &Testkit) -> PathBuf {
    kit.layout()
        .data_dir(&crabitty_plugin_api::PluginId::parse(ID).unwrap())
}

fn all_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(all_bytes(&p));
            } else if let Ok(b) = std::fs::read(&p) {
                out.extend(b);
            }
        }
    }
    out
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

fn status_text(kit: &Testkit) -> Option<String> {
    kit.contributions()
        .status
        .iter()
        .find(|s| s.plugin == ID && s.item == "state")
        .map(|s| s.text.clone())
}

fn commands_logged(kit: &Testkit) -> usize {
    all_bytes(&data_dir(kit).join("log2"))
        .split(|&b| b == b'\n')
        .filter(|l| contains(l, "\"kind\":\"command\""))
        .count()
}

#[test]
fn bundled_audit_log_records_commands_from_the_event_stream_and_verifies() {
    let r = root("main");
    let mut kit = start(&r, None);
    kit.wait_for("the status segment", |k| {
        status_text(k).is_some_and(|t| t.starts_with("Audit"))
    });
    // Output encryption on, in the real sandbox: the output key was made
    // and kept in the keychain, sealing works in the plugin's process
    // (its self-test), and the key never reaches a file.
    let output_key = {
        let s = kit.fake.secrets.0.lock().unwrap();
        s.iter()
            .find_map(|((_, name), v)| (name == OUTPUT_KEY_NAME).then(|| v.clone()))
            .expect("the output key is in the keychain")
    };
    assert!(output_key.starts_with("chacha20poly1305:"), "{output_key}");
    assert!(
        !kit.log().iter().any(|l| l.contains("not encrypted")),
        "{:?}",
        kit.log()
    );
    let out = data_dir(&kit).join("out");
    assert!(
        out.join("spool").is_dir(),
        "the output folder and its spool"
    );
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
    // The core's command log, as a pane with shell integration feeds it.
    log_command(&kit, &format!("export GITHUB_TOKEN={SECRET}"), 0);
    log_command(&kit, "deploy internal-4242 --force", 1);
    log_command(&kit, "ls -la", 0);
    kit.wait_for("three command records", |k| commands_logged(k) >= 3);

    // Verify through the action.
    kit.take_requests();
    kit.run_action("verify", None);
    let report = kit.wait_request("the verify panel", |r| match r {
        PluginRequest::ShowPanel(m) if m.panel == "verify" => match &m.content {
            PanelContent::Text(t) => Some(t.clone()),
            _ => None,
        },
        _ => None,
    });
    assert!(report.starts_with("The log is intact."), "{report}");
    let key_hex = {
        let s = kit.fake.secrets.0.lock().unwrap();
        let (service, v) = s
            .iter()
            .find_map(|((service, name), v)| (name == KEY_NAME).then_some((service, v)))
            .expect("the signing key is in the keychain");
        assert!(service.ends_with(ID), "namespaced to the plugin: {service}");
        v.strip_prefix("ed25519:").unwrap().to_owned()
    };
    let public = chain::Signer::from_seed(&chain::unhex::<32>(&key_hex).unwrap()).public();
    assert!(report.contains(&chain::hex(&public)), "{report}");

    // The list shows the redacted command lines.
    kit.take_requests();
    kit.run_action("list", None);
    let rows = kit.wait_request("the log panel", |r| match r {
        PluginRequest::ShowPanel(m) if m.panel == "log" => match &m.content {
            PanelContent::List { rows, .. } => Some(rows.clone()),
            _ => None,
        },
        _ => None,
    });
    let shown = format!("{rows:?}");
    assert!(shown.contains("[REDACTED:"), "{shown}");
    assert!(shown.contains("[REDACTED:user-1]"), "{shown}");
    assert!(!shown.contains(SECRET), "{shown}");

    // Export through the host's file dialog and `files.write`.
    let out = r.join("export.jsonl");
    kit.take_requests();
    kit.run_action("export", None);
    let prompt = kit.wait_request("the save dialog", |r| match r {
        PluginRequest::ChooseFile {
            prompt, save: true, ..
        } => Some(*prompt),
        _ => None,
    });
    kit.ui_event(UiEvent::FileChosen(prompt, out.clone()));
    kit.wait_for("the export file", |_| {
        std::fs::metadata(&out).is_ok_and(|m| m.len() > 0)
    });
    let export = std::fs::read(&out).unwrap();
    let rep = verify::verify_segments(
        &[("export".into(), export.clone())],
        Mode::Export,
        &Options {
            expected_key: Some(public),
            ..Options::default()
        },
    );
    assert!(rep.ok() && rep.sealed, "{rep}");
    assert!(!contains(&export, SECRET));

    // Disabled live: the session ends with a checkpoint; the log in its
    // data directory verifies offline and holds no secret.
    kit.set_enabled(false);
    kit.wait_for("disabled", |k| k.state() == Some(PluginState::Disabled));
    let rep = verify::verify_path(
        &data_dir(&kit),
        &Options {
            expected_key: Some(public),
            ..Options::default()
        },
    )
    .unwrap();
    assert!(rep.ok(), "{rep}");
    let everything = all_bytes(&data_dir(&kit));
    assert!(!contains(&everything, SECRET));
    assert!(
        !contains(&everything, &key_hex),
        "the signing key reached a file"
    );
    assert!(
        !contains(&everything, &output_key["chacha20poly1305:".len()..]),
        "the output key reached a file"
    );
    // Records while disabled are a gap the next session reports first.
    log_command(&kit, "while-disabled", 0);
    kit.set_enabled(true);
    kit.wait_for("active again", |k| k.state() == Some(PluginState::Active));
    log_command(&kit, "after", 0);
    kit.wait_for("the record after", |k| {
        contains(&all_bytes(&data_dir(k).join("log2")), "\"after\"")
    });
    let log = all_bytes(&data_dir(&kit).join("log2"));
    assert!(contains(&log, "\"kind\":\"gap\""), "a gap record");
    assert!(!contains(&log, "while-disabled"));
    drop(kit);
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn bundled_audit_log_without_a_keychain_continues_unsigned() {
    let r = root("nokey");
    let mut kit = start(&r, Some(Arc::new(NoKeychain)));
    log_command(&kit, "id", 0);
    kit.wait_for("the record", |k| commands_logged(k) >= 1);
    kit.wait_for("the unsigned status", |k| {
        status_text(k).is_some_and(|t| t.contains("not signed"))
    });
    kit.shutdown();
    let rep = verify::verify_path(&data_dir(&kit), &Options::default()).unwrap();
    let p = rep.primary();
    assert!(rep.ok() && p.signed == 0 && p.unsigned > 0, "{rep}");
    assert_eq!(p.gaps.get("signing-unavailable"), Some(&1), "{rep}");
    assert!(!contains(&all_bytes(&data_dir(&kit)), "ed25519:"));
    drop(kit);
    let _ = std::fs::remove_dir_all(&r);
}

/// Asks the plugin one question of its history view through the host, and
/// asks again while the answer says more is coming.
fn ask_view(
    kit: &mut Testkit,
    id: &mut u64,
    request: crabitty_core::views::ViewRequest,
) -> crabitty_core::views::ViewAnswer {
    use crabitty_core::plugins::PluginBridge;
    use crabitty_core::views::ViewAnswer;
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        *id += 1;
        let want = *id;
        let now = kit
            .host()
            .view_request(ID, "history", want, request.clone());
        let answer = match now {
            Some(a) => a,
            None => kit.wait_request("a view answer", |r| match r {
                PluginRequest::ViewAnswer { id, answer, .. } if *id == want => Some(answer.clone()),
                _ => None,
            }),
        };
        let pending = match &answer {
            ViewAnswer::Hits(Ok(h)) => h.pending,
            ViewAnswer::Page(Ok(p)) => p.pending,
            _ => false,
        };
        if !pending || Instant::now() > end {
            return answer;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn search_hits(kit: &mut Testkit, id: &mut u64, q: &str) -> Vec<crabitty_core::views::Hit> {
    use crabitty_core::views::{ViewAnswer, ViewRequest};
    match ask_view(
        kit,
        id,
        ViewRequest::Search {
            query: q.into(),
            next: None,
            max: 50,
        },
    ) {
        // The first hit says what is searched.
        ViewAnswer::Hits(Ok(h)) => h
            .hits
            .into_iter()
            .filter(|x| x.source != crabitty_plugin_audit_log::history::SCOPE)
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn page_of(kit: &mut Testkit, id: &mut u64, source: &str) -> crabitty_core::views::Page {
    use crabitty_core::views::{Direction, ViewAnswer, ViewRequest};
    match ask_view(
        kit,
        id,
        ViewRequest::Timeline {
            source: source.into(),
            anchor: None,
            direction: Direction::Older,
            max: 50,
        },
    ) {
        ViewAnswer::Page(Ok(p)) => p,
        other => panic!("{other:?}"),
    }
}

/// The history view through the real host: the action and the status
/// item's action open it; its questions are answered; with encryption on,
/// stored output (written sealed into the plugin's folder by a second
/// instance: the test's own panes have no program that prints) comes back
/// in a timeline, opened in the sandbox with the key from the keychain.
#[test]
fn bundled_audit_log_answers_the_history_view() {
    use crabitty_core::views::{Body, ViewAnswer, ViewRequest, ViewStart};
    let r = root("view");
    let mut kit = start(&r, None);
    log_command(&kit, "deploy history-marker", 0);
    kit.wait_for("the record", |k| commands_logged(k) >= 1);
    kit.take_requests();
    kit.run_action("show", None);
    let start = kit.wait_request("the view opened", |r| match r {
        PluginRequest::OpenView { view, start, .. } if view == "history" => Some(start.clone()),
        _ => None,
    });
    assert_eq!(start, ViewStart::Search(String::new()));
    let key = {
        let s = kit.fake.secrets.0.lock().unwrap();
        s.iter()
            .find_map(|((_, name), v)| (name == OUTPUT_KEY_NAME).then(|| v.clone()))
            .expect("the output key")
    };
    common::second_writer(
        &data_dir(&kit),
        "00000000000000bb",
        Some(&key),
        &[(7, "cat notes.txt", b"\x1b[32mgreen notes\x1b[0m\r\n")],
    );
    let mut id = 0;
    // The command the host reported: found, its pane's timeline answered.
    // The host captures output now; this command's pane printed nothing
    // (the test reports a command without a program behind it), so its
    // body is that sentence.
    let hits = search_hits(&mut kit, &mut id, "history-marker");
    assert_eq!(hits.len(), 1, "{hits:?}");
    let page = page_of(&mut kit, &mut id, &hits[0].source);
    let b = page
        .blocks
        .iter()
        .find(|b| b.command == "deploy history-marker")
        .expect("the command");
    assert!(
        matches!(&b.body, Body::Missing(m) if m == "The command wrote nothing."),
        "{:?}",
        b.body
    );
    // Sealed output of the second instance, opened in the sandbox.
    let hits = search_hits(&mut kit, &mut id, "notes.txt");
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].source, "local|00000000000000bb|7");
    let page = page_of(&mut kit, &mut id, &hits[0].source);
    let b = page
        .blocks
        .iter()
        .find(|b| b.command == "cat notes.txt")
        .expect("the command");
    let Body::Output(o) = &b.body else {
        panic!("{:?}", b.body)
    };
    assert!(contains(&o.bytes, "\x1b[32mgreen notes"), "{o:?}");
    assert_eq!(o.cols, 80);
    // Its details.
    let ViewAnswer::Details(Ok(d)) = ask_view(
        &mut kit,
        &mut id,
        ViewRequest::Details {
            source: hits[0].source.clone(),
            block: b.id.clone(),
        },
    ) else {
        panic!("details")
    };
    assert_eq!(d.title, "cat notes.txt");
    drop(kit);
    let _ = std::fs::remove_dir_all(&r);
}
