//! WIT conformance from both SDKs (plugins spec 14.3, 15.1 item 2): the
//! Rust and the Go conformance plugins (`sdk/rust/conformance`,
//! `sdk/go/examples/conformance`; committed as `fixtures/conformance-rust.wasm`
//! and `fixtures/conformance-go.wasm`, rebuilt by `fixtures/build-sdk.sh`)
//! run the same script against the real host: every host function, every
//! export, every event kind the testkit can produce, every capability class
//! granted and denied. Each writes its results as `C <step> <result>` log
//! lines; the two logs must be identical, and the same assertions hold for
//! both.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use crabitty_core::events::CommandRecord;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::{CoreEvent, Invocation, PluginBridge, PluginRequest, UiEvent};
use crabitty_plugin_testkit::{FakePanes, Testkit, fixtures_dir};

const ID: &str = "dev.test.conformance";

/// Compiles a component once for the whole test process (Cranelift in a
/// debug build takes about 20 s for a Go component; the testkit remembers
/// the result, and this lock keeps parallel tests from compiling it twice).
fn warm(lang: &str) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let bytes = std::fs::read(fixtures_dir().join(format!("conformance-{lang}.wasm"))).unwrap();
    crabitty_plugin_testkit::InProcessCompiler::compile_bytes(&bytes).unwrap();
}

fn kit(lang: &str, granted: bool) -> Testkit {
    warm(lang);
    let mut b = Testkit::load(fixtures_dir().join(format!("conformance-{lang}.wasm")))
        .manifest_file(fixtures_dir().join("conformance.toml"))
        .pane(FakePanes::pane(1, "shell"), &["one", "two", "three"])
        .pane(FakePanes::pane(2, "other"), &["x"])
        .clipboard("from the clipboard")
        .setting("limit", "7")
        .respond(
            "https://api.example.com:443/x",
            200,
            b"pong",
            &[("Content-Type", "text/plain")],
        );
    if granted {
        b = b.grant_all();
    }
    b.start().unwrap()
}

/// The conformance lines of the log, without the `[info] C ` prefix.
fn lines(kit: &Testkit) -> Vec<String> {
    kit.log()
        .iter()
        .filter_map(|l| l.strip_prefix("[info] C ").map(str::to_owned))
        .collect()
}

fn step(kit: &mut Testkit, s: &str) {
    kit.run_action("step", Some(s));
}

/// Waits until a line equal to (or, ending in `*`, starting with) `want`
/// appears after the first `from` lines.
fn wait_line(kit: &mut Testkit, from: usize, want: &str) {
    let want = want.to_owned();
    kit.wait_for(&format!("line {want:?}"), |k| {
        lines(k)
            .iter()
            .skip(from)
            .any(|l| match want.strip_suffix('*') {
                Some(p) => l.starts_with(p),
                None => *l == want,
            })
    });
}

fn record() -> CommandRecord {
    let now = Instant::now();
    CommandRecord {
        window: WindowId(1),
        tab: TabId(1),
        pane: PaneId(1),
        input_started: None,
        output_started: Some(now),
        finished: now,
        duration: Some(Duration::from_millis(5)),
        finished_at: SystemTime::now(),
        exit_code: Some(2),
        cwd: Some("/tmp".into()),
        command: Some("make test".into()),
        facts: Default::default(),
        outcome: Default::default(),
    }
}

/// Produces one event in the fakes.
type Producer = Box<dyn Fn(&mut Testkit)>;

/// Runs the whole script and returns the conformance lines.
fn script(lang: &str, granted: bool) -> Vec<String> {
    let mut k = kit(lang, granted);
    for s in [
        "log",
        "list-panes",
        "pane:1",
        "pane:9",
        "focused",
        "focus:1",
        "read-rows:1",
        "send-text:1",
        "profiles",
        "open-sh",
        "notify",
        "status",
        "status-hide",
        "status-undeclared",
        "panel-text",
        "panel-undeclared",
        "files-bad",
        "palette",
        "palette-foreign",
        "storage",
        "secrets",
        "net",
        "net:https://other.example.com/x",
        "clip-write",
        "settings",
        "timer-cancel",
    ] {
        step(&mut k, s);
    }

    // Opening a pane waits for the core's answer.
    if granted {
        k.start_action("step", Some("open"), Invocation::default());
        let token = k.wait_request("an open request", |r| match r {
            PluginRequest::OpenPane { token, .. } => Some(*token),
            _ => None,
        });
        k.fake
            .panes
            .panes
            .lock()
            .unwrap()
            .push(FakePanes::pane(7, "ssh"));
        PluginBridge::pane_opened(k.host(), ID, token, Ok(PaneId(7)));
        k.wait_idle();
    } else {
        step(&mut k, "open");
    }
    step(&mut k, "send-text:7");

    // Prompts, answered through the core's UI events.
    let prompt_id = |k: &mut Testkit| {
        k.wait_request("a prompt", |r| match r {
            PluginRequest::Confirm { prompt, .. }
            | PluginRequest::TextPrompt { prompt, .. }
            | PluginRequest::Pick { prompt, .. } => Some(*prompt),
            _ => None,
        })
    };
    for (s, answer) in [("confirm", 0), ("text", 1), ("pick", 2), ("confirm", 3)] {
        k.take_requests();
        let n = lines(&k).len();
        step(&mut k, s);
        if !granted {
            continue;
        }
        let id = prompt_id(&mut k);
        match answer {
            0 => k.ui_event(UiEvent::Confirmed(id, true)),
            1 => k.ui_event(UiEvent::Text(id, "typed".into())),
            2 => k.ui_event(UiEvent::Picked(id, "b".into())),
            _ => {
                step(&mut k, "close-prompt");
                k.ui_event(UiEvent::Cancelled(id))
            }
        };
        wait_line(&mut k, n, "ui *");
    }

    // Panels and their events.
    step(&mut k, "panel-list");
    step(&mut k, "panel-form");
    if granted {
        for e in [
            UiEvent::Row {
                panel: "main".into(),
                row: "r1".into(),
                action: "open".into(),
            },
            UiEvent::Button {
                panel: "main".into(),
                button: "close".into(),
            },
            UiEvent::Submitted {
                panel: "main".into(),
                button: "save".into(),
                values: vec![("name".into(), "n".into()), ("on".into(), "false".into())],
            },
            UiEvent::PanelClosed("main".into()),
        ] {
            let n = lines(&k).len();
            k.ui_event(e);
            wait_line(&mut k, n, "ui *");
        }
    }
    step(&mut k, "close-panel");

    // The file dialog grants one file.
    k.take_requests();
    step(&mut k, "choose-file");
    if granted {
        let id = k.wait_request("a file dialog", |r| match r {
            PluginRequest::ChooseFile { prompt, .. } => Some(*prompt),
            _ => None,
        });
        let path: PathBuf = k.root().join("chosen.txt");
        std::fs::write(&path, "file content").unwrap();
        let n = lines(&k).len();
        k.ui_event(UiEvent::FileChosen(id, path.clone()));
        wait_line(&mut k, n, "ui file-chosen *");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "written");
    }

    // clipboard.read asks at first use, whatever was granted at install
    // (spec 7.1): allowed in one run, declined in the other.
    k.take_requests();
    k.start_action("step", Some("clip-read"), Invocation::default());
    let id = prompt_id(&mut k);
    k.ui_event(UiEvent::Confirmed(id, granted));

    // Events of every kind the testkit can produce.
    step(
        &mut k,
        "subscribe:panes,pane-state,commands,output,bell,settings,appearance",
    );
    if !granted {
        step(&mut k, "subscribe:settings,appearance");
    }
    let events: Vec<(Producer, &str, bool)> = vec![
        (
            Box::new(|k| {
                k.core_event(CoreEvent::PaneOpened {
                    window: WindowId(1),
                    tab: TabId(1),
                    pane: PaneId(2),
                });
            }),
            "event pane-opened 2",
            true,
        ),
        (
            Box::new(|k| {
                k.core_event(CoreEvent::PaneFocused(PaneId(2)));
            }),
            "event pane-focused 2",
            true,
        ),
        (
            Box::new(|k| {
                k.core_event(CoreEvent::TitleChanged(PaneId(2), "vim".into()));
            }),
            "event title 2 vim",
            true,
        ),
        (
            Box::new(|k| {
                k.core_event(CoreEvent::CwdChanged(PaneId(2), "/srv".into()));
            }),
            "event cwd 2 /srv",
            true,
        ),
        (
            Box::new(|k| {
                k.core_event(CoreEvent::Bell(PaneId(1)));
            }),
            "event bell 1",
            true,
        ),
        (
            Box::new(|k| {
                k.fake.panes.output(1, &["out 1", "out 2"]);
            }),
            "event output 1 out 1|out 2",
            true,
        ),
        (
            Box::new(|k| {
                k.fake.commands.push(record());
            }),
            "event command 1 make test /tmp 2 5",
            true,
        ),
        (
            Box::new(|k| {
                k.core_event(CoreEvent::PaneClosed(PaneId(2)));
            }),
            "event pane-closed 2",
            true,
        ),
        (
            Box::new(|k| {
                k.core_event(CoreEvent::ConfigReloaded);
            }),
            "event settings",
            false,
        ),
        (
            Box::new(|k| {
                k.core_event(CoreEvent::Appearance(true));
            }),
            "event appearance true",
            false,
        ),
    ];
    for (send, want, needs_grant) in events {
        if needs_grant && !granted {
            continue;
        }
        let n = lines(&k).len();
        send(&mut k);
        wait_line(&mut k, n, want);
    }
    step(&mut k, "unsubscribe");

    // A host-driven timer.
    let n = lines(&k).len();
    step(&mut k, "timer");
    wait_line(&mut k, n, "timer-fired *");

    // The action context reaches the plugin; an action's error is a banner.
    k.run_action_in(
        "other",
        None,
        Invocation {
            window: Some(WindowId(1)),
            pane: Some(PaneId(2)),
        },
    );
    k.take_requests();
    step(&mut k, "fail");
    assert!(k.requests().iter().any(|r| matches!(
        r,
        PluginRequest::Refused { message, .. }
            if message.contains(" did not run: ") && message.contains("boom")
    )));
    // Live disable deactivates.
    k.set_enabled(false);
    wait_line(&mut k, 0, "deactivate ok");
    lines(&k)
}

/// Assertions that hold for either language.
fn check(lang: &str, granted: bool, l: &[String]) {
    let has = |want: &str| {
        assert!(
            l.iter().any(|x| x == want),
            "{lang} granted={granted}: no line {want:?} in\n{}",
            l.join("\n")
        );
    };
    has("log ok");
    has("storage.read-missing err gone");
    has("storage.bad-key err invalid: keys are 1 to 256 bytes");
    assert!(l.iter().any(|x| x.starts_with("files-bad err ")));
    assert!(l.iter().any(|x| x.starts_with("status-undeclared err ")));
    has("storage.set ok");
    has("storage.get ok v1");
    has("storage.keys ok k1|k2");
    has("storage.get-missing ok -");
    has("storage.read ok one+two");
    has("storage.list-dir ok a.txt");
    has("settings ok label=\"Failed\"|limit=7 label=Failed limit=7");
    has("other window=1 pane=2");
    has("deactivate ok");
    has("event settings");
    has("event appearance true");
    assert!(
        l.iter()
            .any(|x| x.starts_with("storage.escape err invalid"))
    );
    assert!(
        l.iter()
            .any(|x| x.starts_with("palette-foreign err invalid"))
    );
    assert!(l.iter().any(|x| x.starts_with("timer-fired ")));
    if granted {
        assert!(l[0].starts_with("activate onCommand:step api=1.0.0-draft.1 granted="));
        assert!(l[0].ends_with("restored=- has-notify=true"), "{}", l[0]);
        has(
            "list-panes ok 1:shell:/home/user:bash:24x80:true:false|2:other:/home/user:bash:24x80:false:false",
        );
        has("pane ok 1:shell:/home/user:bash:24x80:true:false");
        has("pane err gone");
        has("focused ok 1");
        has("focus ok");
        has("read-rows ok two|three");
        has("send-text err denied: pty.write:any");
        has("profiles ok");
        has("open-sh err denied: pane.open:sh");
        has("open ok 7");
        has("send-text ok");
        has("notify ok");
        has("status ok");
        has("status-hide ok");
        has("panel-text ok");
        has("panel-list ok");
        has("panel-form ok");
        // The user closed it first (PanelClosed above).
        has("close-panel err gone");
        has("palette ok");
        has("secrets.set ok");
        has("secrets.get ok s3cret");
        has("secrets ok -");
        has("net ok 200 pong text/plain");
        assert!(l.iter().any(|x| x.starts_with("net err denied")));
        has("clip-write ok");
        has("clip-read ok from the clipboard");
        // Prompt ids are the host's; only their form is checked here (the
        // two languages still get the same ones).
        assert!(
            l.iter()
                .any(|x| x.starts_with("ui text ") && x.ends_with(" typed"))
        );
        assert!(
            l.iter()
                .any(|x| x.starts_with("ui picked ") && x.ends_with(" b"))
        );
        has("ui row main r1 open");
        has("ui button main close");
        has("ui submitted main save name=n|on=false name=n");
        has("ui panel-closed main");
        has("file-read ok file content");
        has("file-write ok");
        has("event pane-opened 2");
        has("event command 1 make test /tmp 2 5");
        has("event output 1 out 1|out 2");
        assert!(
            l.iter()
                .any(|x| x.starts_with("ui confirmed ") && x.ends_with(" true"))
        );
        assert!(l.iter().any(|x| x.starts_with("ui cancelled ")));
    } else {
        assert!(
            l[0].ends_with("granted= restored=- has-notify=false"),
            "{}",
            l[0]
        );
        for (s, cap) in [
            ("list-panes", "terminal.info"),
            ("focus", "terminal.info"),
            ("read-rows", "scrollback.read"),
            ("notify", "ui.notify"),
            ("status", "ui.status"),
            ("panel-text", "ui.panel"),
            ("confirm", "ui.prompt"),
            ("choose-file", "ui.file-dialog"),
            ("clip-write", "clipboard.write"),
            ("clip-read", "clipboard.read"),
            ("profiles", "profiles"),
            ("open", "pane.open:ssh"),
            ("secrets", "secrets"),
            ("subscribe", "terminal.info"),
        ] {
            assert!(
                l.iter()
                    .any(|x| x.starts_with(&format!("{s} err denied: {cap}"))),
                "{lang}: {s} not denied with {cap}:\n{}",
                l.join("\n")
            );
        }
        assert!(l.iter().any(|x| x.starts_with("net err denied")));
        // Calls needing no capability still work.
        has("palette ok");
        has("storage.write ok");
    }
}

fn compare(granted: bool) {
    let rust = script("rust", granted);
    check("rust", granted, &rust);
    let go = script("go", granted);
    check("go", granted, &go);
    if rust != go {
        let n = rust.len().max(go.len());
        let diff: Vec<String> = (0..n)
            .filter(|i| rust.get(*i) != go.get(*i))
            .map(|i| format!("{i}: rust {:?}\n{i}:   go {:?}", rust.get(i), go.get(i)))
            .collect();
        panic!("the Rust and Go logs differ:\n{}", diff.join("\n"));
    }
    println!(
        "OBSERVED: {} identical conformance lines (granted={granted})",
        rust.len()
    );
}

#[test]
fn rust_and_go_agree_with_every_capability_granted() {
    compare(true);
}

#[test]
fn rust_and_go_agree_with_nothing_granted() {
    compare(false);
}

/// `save-state` and `restored-state` through a developer-mode reload.
#[test]
fn save_state_survives_a_developer_reload_in_both_languages() {
    for lang in ["rust", "go"] {
        warm(lang);
        let dir =
            std::env::temp_dir().join(format!("conformance-dev-{lang}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(
            fixtures_dir().join("conformance.toml"),
            dir.join("plugin.toml"),
        )
        .unwrap();
        std::fs::copy(
            fixtures_dir().join(format!("conformance-{lang}.wasm")),
            dir.join("conformance.wasm"),
        )
        .unwrap();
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
        assert_eq!(kit.host().add_dev(dir.clone()).unwrap(), ID);
        let action = crabitty_config::ActionRef::parse(&format!("{ID}.step:log")).unwrap();
        kit.host()
            .run_action(&action, Invocation::default())
            .unwrap();
        kit.wait_idle();
        kit.host().reload(ID);
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let log = kit.host().plugin_log(ID);
            if log.iter().any(|l| l.contains("restored=conformance-state")) {
                break;
            }
            assert!(Instant::now() < end, "{lang}: {log:#?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(kit);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
