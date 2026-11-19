//! The plugin host's probe fixture. Every action logs one line
//! `RESULT <action> <outcome>` that the host's tests read from the
//! plugin's log; misbehaving actions (loops, memory bombs, traps) test the
//! host's limits.

use crabitty_plugin_sdk::host::{
    clipboard, events, files, log, net, palette, profiles, secrets, settings, storage, terminal,
    timers, ui,
};
use crabitty_plugin_sdk::types::{KeyValue, LogLevel};
use crabitty_plugin_sdk::{ActionContext, Activation, Event, Plugin, UiEvent};

struct Probe;

fn say(line: &str) {
    log::write(LogLevel::Info, line);
}

fn result<T: core::fmt::Debug, E: core::fmt::Debug>(action: &str, r: Result<T, E>) {
    let outcome = match r {
        Ok(v) => format!("ok {v:?}"),
        Err(e) => format!("err {e:?}"),
    };
    say(&format!("RESULT {action} {outcome}"));
}

fn arg_u64(a: &Option<String>) -> u64 {
    a.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn kinds(spec: &str) -> events::Kinds {
    let mut k = events::Kinds::empty();
    for w in spec.split(',') {
        k = k
            | (match w {
                "panes" => events::Kinds::PANES,
                "pane-state" => events::Kinds::PANE_STATE,
                "commands" => events::Kinds::COMMANDS,
                "output" => events::Kinds::OUTPUT,
                "bell" => events::Kinds::BELL,
                "settings" => events::Kinds::SETTINGS,
                "appearance" => events::Kinds::APPEARANCE,
                "recording" => events::Kinds::RECORDING,
                _ => events::Kinds::empty(),
            });
    }
    k
}

impl Plugin for Probe {
    fn activate(info: Activation) -> Result<(), String> {
        say(&format!(
            "ACTIVATE reason={} api={} granted={} restored={:?}",
            info.reason,
            info.api_version,
            info.granted.join(","),
            info.restored_state.as_deref().map(String::from_utf8_lossy)
        ));
        if storage::get("fail-activate").ok().flatten().is_some() {
            return Err("asked to fail".into());
        }
        Ok(())
    }

    fn deactivate() {
        say("DEACTIVATE");
    }

    fn save_state() -> Option<Vec<u8>> {
        Some(b"saved-by-probe".to_vec())
    }

    fn on_uri(uri: String) -> Result<(), String> {
        say(&format!("URI {uri}"));
        if uri.contains("fail") {
            return Err("the link failed on purpose".into());
        }
        Ok(())
    }

    fn run_action(id: String, arg: Option<String>, ctx: ActionContext) -> Result<(), String> {
        let a = id.as_str();
        match a {
            "echo" => say(&format!(
                "RESULT echo arg={arg:?} window={:?} pane={:?}",
                ctx.window, ctx.pane
            )),
            "fail" => return Err("the action failed on purpose".into()),
            "notify" => result(
                a,
                ui::notify("Probe", "hello\u{202e}world", ui::Urgency::Normal),
            ),
            "list-panes" => result(a, terminal::list_panes().map(|p| p.len())),
            "pane" => result(a, terminal::pane(arg_u64(&arg)).map(|p| p.title)),
            "read-rows" => result(a, terminal::read_rows(arg_u64(&arg), 0, 3)),
            "read-many" => result(a, terminal::read_rows(arg_u64(&arg), 0, 5000)),
            "send-text" => result(
                a,
                terminal::send_text(arg_u64(&arg), "echo hi\n", terminal::SendMode::Typed),
            ),
            "open-argv" => {
                let exe = arg.unwrap_or_else(|| "ssh".into());
                result(
                    a,
                    terminal::open(&terminal::OpenRequest {
                        profile: None,
                        argv: Some(vec![exe, "--".into(), "host".into()]),
                        cwd: None,
                        placement: terminal::Placement::NewTab,
                        window: None,
                    }),
                )
            }
            "open-profile" => result(
                a,
                terminal::open(&terminal::OpenRequest {
                    profile: Some(arg.unwrap_or_else(|| "default".into())),
                    argv: None,
                    cwd: None,
                    placement: terminal::Placement::SplitRight,
                    window: None,
                }),
            ),
            "focus" => result(a, terminal::focus(arg_u64(&arg))),
            "set-profiles" => {
                let exe = arg.unwrap_or_else(|| "ssh".into());
                result(
                    a,
                    profiles::set_profiles(&[profiles::Profile {
                        name: "box".into(),
                        argv: vec![exe, "--".into(), "box".into()],
                        cwd: None,
                        env: vec![KeyValue {
                            key: "TERM_X".into(),
                            value: "1".into(),
                        }],
                        keywords: "lab".into(),
                        theme: None,
                    }]),
                )
            }
            "subscribe" => result(
                a,
                events::subscribe(kinds(arg.as_deref().unwrap_or("")), None),
            ),
            "status" => result(
                a,
                ui::set_status(
                    "count",
                    None,
                    Some(&ui::Status {
                        text: arg.unwrap_or_else(|| "n".into()),
                        tooltip: None,
                        action: Some("echo:from-status".into()),
                        tone: ui::Tone::Accent,
                    }),
                ),
            ),
            "status-undeclared" => result(a, ui::set_status("nope", None, None)),
            "status-flood" => {
                let mut limited = 0;
                let mut last_ok = 0;
                for i in 0..500 {
                    let r = ui::set_status(
                        "count",
                        None,
                        Some(&ui::Status {
                            text: format!("{i}"),
                            tooltip: None,
                            action: None,
                            tone: ui::Tone::Normal,
                        }),
                    );
                    if r.is_err() {
                        limited += 1;
                    } else {
                        last_ok = i;
                    }
                }
                say(&format!(
                    "RESULT status-flood limited={limited} last_ok={last_ok}"
                ));
            }
            "notify-flood" => {
                let mut limited = 0;
                for _ in 0..1000 {
                    if ui::notify("x", "y", ui::Urgency::Low).is_err() {
                        limited += 1;
                    }
                }
                say(&format!("RESULT notify-flood limited={limited}"));
            }
            "log-flood" => {
                for i in 0..1000 {
                    log::write(LogLevel::Debug, &format!("flood {i}"));
                }
            }
            "prompt" => result(
                a,
                ui::open_prompt(
                    None,
                    &ui::Prompt::Confirm(ui::ConfirmPrompt {
                        title: "Sure?".into(),
                        detail: "".into(),
                        accept_label: "Yes".into(),
                        destructive: false,
                    }),
                ),
            ),
            "pick" => result(
                a,
                ui::open_prompt(
                    None,
                    &ui::Prompt::Pick(vec![ui::PickItem {
                        id: "one".into(),
                        title: "One".into(),
                        detail: None,
                        keywords: "".into(),
                    }]),
                ),
            ),
            "panel" => result(
                a,
                ui::show_text_panel("main", None, "Report", "line 1\nline 2", &[]),
            ),
            "panel-undeclared" => result(a, ui::show_text_panel("other", None, "Report", "x", &[])),
            "close-panel" => result(a, ui::close_panel("main")),
            "choose-file" => result(a, ui::choose_file(ui::FileDialogMode::Open, "Pick", None)),
            "files-read" => result(a, files::read(arg_u64(&arg)).map(|b| b.len())),
            "palette" => result(
                a,
                palette::set_entries(&[palette::Entry {
                    action: "echo".into(),
                    argument: Some("dyn".into()),
                    title: "Echo dyn".into(),
                    keywords: "dynamic".into(),
                }]),
            ),
            "palette-foreign" => result(
                a,
                palette::set_entries(&[palette::Entry {
                    action: "other.plugin.thing".into(),
                    argument: None,
                    title: "x".into(),
                    keywords: "".into(),
                }]),
            ),
            "kv" => {
                result("kv-set", storage::set("k", b"v"));
                result("kv-get", storage::get("k"));
                result("kv-keys", storage::keys(""));
            }
            "storage-escape" => {
                for p in [
                    "../escape",
                    "/etc/passwd",
                    "a/../../b",
                    ".hidden",
                    "a\\b",
                    "x\0y",
                ] {
                    result(
                        &format!("storage-escape {p:?}"),
                        storage::write_file(p, b"x"),
                    );
                }
                result(
                    "storage-escape read",
                    storage::read_file("../../../../etc/passwd"),
                );
                result("storage-escape list", storage::list_dir(".."));
            }
            "quota" => {
                let chunk = vec![7u8; 60 << 10];
                let mut n = 0;
                let mut last = String::new();
                for i in 0..400 {
                    match storage::set(&format!("chunk{i}"), &chunk) {
                        Ok(()) => n += 1,
                        Err(e) => {
                            last = format!("{e:?}");
                            break;
                        }
                    }
                }
                say(&format!("RESULT quota stored={n} then={last}"));
            }
            "secret-get" => result(a, secrets::get("token")),
            "secret-set" => result(a, secrets::set("token", "s3cret")),
            "fetch" => result(
                a,
                net::fetch(&net::Request {
                    method: "GET".into(),
                    url: arg.unwrap_or_else(|| "https://api.example.com/x".into()),
                    headers: vec![],
                    body: vec![],
                    timeout_ms: None,
                })
                .map(|r| (r.status, String::from_utf8_lossy(&r.body).into_owned())),
            ),
            "clip-write" => result(a, clipboard::write_text("copied")),
            "clip-read" => result(a, clipboard::read_text()),
            "timer" => result(a, timers::start(100, arg.as_deref() == Some("repeat"))),
            "settings" => result(
                a,
                settings::get_all().map(|l| {
                    l.into_iter()
                        .map(|kv| format!("{}={}", kv.key, kv.value))
                        .collect::<Vec<_>>()
                }),
            ),
            // Misbehaviour.
            "loop" => {
                let mut x: u64 = 0;
                loop {
                    x = core::hint::black_box(x.wrapping_add(1));
                }
            }
            "bomb" => {
                let mut keep: Vec<Vec<u8>> = Vec::new();
                loop {
                    keep.push(vec![1u8; 1 << 20]);
                    core::hint::black_box(&keep);
                }
            }
            "trap" => panic!("probe trap"),
            "exit" => std::process::exit(3),
            "sleep" => std::thread::sleep(std::time::Duration::from_secs(30)),
            "env" => {
                let vars: Vec<(String, String)> = std::env::vars().collect();
                let args: Vec<String> = std::env::args().collect();
                say(&format!(
                    "RESULT env vars={} args={} cwd={:?}",
                    vars.len(),
                    args.len(),
                    std::env::current_dir().ok()
                ));
            }
            "fs" => {
                result(
                    "fs read",
                    std::fs::read_to_string("/etc/passwd").map(|s| s.len()),
                );
                result("fs readdir", std::fs::read_dir("/").map(|d| d.count()));
                result(
                    "fs create",
                    std::fs::File::create("planted.txt").map(|_| ()),
                );
                result("fs home", std::fs::read_dir(".").map(|d| d.count()));
            }
            // Sockets are not here on purpose: importing `wasi:sockets` would
            // make this whole component fail to link (that is tested with
            // the `sockets.wat` fixture).
            "stdout" => {
                println!("to stdout");
                eprintln!("to stderr");
            }
            "clocks" => {
                let t = std::time::SystemTime::now();
                let i = std::time::Instant::now();
                // RandomState seeds from `wasi:random/insecure-seed`.
                let h = std::hash::BuildHasher::hash_one(
                    &std::collections::hash_map::RandomState::new(),
                    1u8,
                );
                say(&format!(
                    "RESULT clocks wall={} mono={} hashed={}",
                    t.duration_since(std::time::UNIX_EPOCH)
                        .is_ok_and(|d| d.as_secs() > 1_000_000_000),
                    i.elapsed().as_secs() < 5,
                    h != 0
                ));
            }
            other => return Err(format!("unknown action {other}")),
        }
        Ok(())
    }

    fn on_events(batch: Vec<Event>) {
        let mut lost = 0u64;
        let mut n = 0usize;
        let mut desc = String::new();
        for e in &batch {
            match e {
                Event::Lost(l) => lost += l.count,
                other => {
                    n += 1;
                    if desc.len() < 200 {
                        desc.push_str(&format!("{:?};", core::mem::discriminant(other)));
                    }
                }
            }
            if let Event::Output(o) = e {
                let joined = o.lines.join("|");
                if joined.len() > 200 {
                    say(&format!(
                        "OUTPUT {} long len={} ellipsis={}",
                        o.pane,
                        joined.len(),
                        joined.ends_with('\u{2026}')
                    ));
                } else {
                    say(&format!("OUTPUT {} {joined}", o.pane));
                }
            }
            if let Event::CommandFinished(c) = e {
                say(&format!("COMMAND pane={} exit={:?}", c.pane, c.exit_code));
            }
        }
        say(&format!("EVENTS n={n} lost={lost}"));
    }

    fn on_timer(id: u64) {
        say(&format!("TIMER {id}"));
    }

    fn on_ui(event: UiEvent) {
        say(&format!("UI {event:?}"));
    }
}

crabitty_plugin_sdk::export!(Probe);
