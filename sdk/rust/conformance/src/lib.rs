//! The Rust WIT conformance plugin (plugins spec 14.3). The Go twin is
//! `sdk/go/examples/conformance`; both write every result as a log line
//! `C <step> <result>` in the same text form, and the testkit's
//! `conformance.rs` checks that the two logs are identical and right.
//!
//! Forms: `ok`, `ok <value>`, `err <error>` (the SDKs' error text); lists
//! joined with `|`; a missing option is `-`; panes are
//! `<id>:<title>:<cwd>:<foreground>:<rows>x<cols>:<focused>:<opened-by-caller>`.

use std::cell::{Cell, RefCell};

use crabitty_plugin_sdk::events::{self, Event, Kinds};
use crabitty_plugin_sdk::terminal::{self, Open, PaneInfo, Placement, SendMode};
use crabitty_plugin_sdk::ui::{
    self, Button, Confirm, Field, FileDialogMode, FormPanel, ListPanel, Notification, Pick,
    PickItem, Row, Status, TextPanel, TextPrompt, Tone, UiEvent, Urgency,
};
use crabitty_plugin_sdk::{
    ActionContext, Activation, Plugin, Result, clipboard, files, log, net, palette, profiles,
    secrets, settings, storage, timers,
};

thread_local! {
    static PROMPT: Cell<u64> = const { Cell::new(0) };
    static STATE: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn emit(step: &str, s: &str) {
    log::info(&format!("C {step} {s}"));
}

fn res<T>(r: Result<T>, f: impl FnOnce(T) -> String) -> String {
    match r {
        Ok(v) => {
            let s = f(v);
            if s.is_empty() {
                "ok".into()
            } else {
                format!("ok {s}")
            }
        }
        Err(e) => format!("err {e}"),
    }
}

fn unit(r: Result<()>) -> String {
    res(r, |()| String::new())
}

fn o(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or("-")
}

fn pane(p: &PaneInfo) -> String {
    format!(
        "{}:{}:{}:{}:{}x{}:{}:{}",
        p.id,
        p.title,
        o(&p.cwd),
        o(&p.foreground),
        p.rows,
        p.cols,
        p.focused,
        p.opened_by_caller
    )
}

fn kinds(spec: &str) -> Kinds {
    let mut k = Kinds::empty();
    for name in spec.split(',') {
        k = k | match name {
            "panes" => Kinds::PANES,
            "pane-state" => Kinds::PANE_STATE,
            "commands" => Kinds::COMMANDS,
            "output" => Kinds::OUTPUT,
            "bell" => Kinds::BELL,
            "settings" => Kinds::SETTINGS,
            "appearance" => Kinds::APPEARANCE,
            "recording" => Kinds::RECORDING,
            _ => Kinds::empty(),
        };
    }
    k
}

fn event(e: &Event) -> String {
    match e {
        Event::PaneOpened(p) => format!("pane-opened {}", p.id),
        Event::PaneClosed(id) => format!("pane-closed {id}"),
        Event::PaneFocused(id) => format!("pane-focused {id}"),
        Event::TitleChanged((id, t)) => format!("title {id} {t}"),
        Event::CwdChanged((id, c)) => format!("cwd {id} {c}"),
        Event::CommandFinished(c) => format!(
            "command {} {} {} {} {}",
            c.pane,
            o(&c.command_line),
            o(&c.cwd),
            c.exit_code.map_or("-".into(), |x| x.to_string()),
            c.duration_ms.map_or("-".into(), |x| x.to_string())
        ),
        Event::Output(l) => format!("output {} {}", l.pane, l.lines.join("|")),
        Event::Bell(id) => format!("bell {id}"),
        Event::SettingsChanged => "settings".into(),
        Event::AppearanceChanged(d) => format!("appearance {d}"),
        Event::Lost(l) => format!("lost {} {}", l.kinds.bits(), l.count),
        Event::Recorded(r) => format!("recorded {} {}", r.pane, r.data.len()),
        Event::RecordingChanged((p, rows, cols, on)) => {
            format!("recording {p} {rows} {cols} {on}")
        }
    }
}

fn step(name: &str, arg: &str) -> std::result::Result<(), String> {
    let num = |s: &str| s.parse::<u64>().unwrap_or(0);
    let out = match name {
        "log" => {
            log::trace("trace line");
            log::debug("debug line");
            log::info("info line");
            log::warn("warn line");
            log::error("error line");
            "ok".into()
        }
        "list-panes" => res(terminal::list_panes(), |v| {
            v.iter().map(pane).collect::<Vec<_>>().join("|")
        }),
        "pane" => res(terminal::pane(num(arg)), |p| pane(&p)),
        "focused" => res(terminal::focused_pane(), |p| {
            p.map_or("-".into(), |p| p.id.to_string())
        }),
        "focus" => unit(terminal::focus(num(arg))),
        "read-rows" => res(terminal::read_rows(num(arg), 0, 2), |v| v.join("|")),
        "send-text" => unit(terminal::send_text(num(arg), "echo hi\n", SendMode::Typed)),
        "open" => res(
            Open::argv(["ssh", "--", "host"])
                .placement(Placement::SplitRight)
                .open(),
            |id| id.to_string(),
        ),
        "open-sh" => res(Open::argv(["sh"]).open(), |id| id.to_string()),
        "profiles" => unit(profiles::set(&[profiles::profile(
            "web1",
            ["ssh", "--", "web1"],
        )])),
        "subscribe" => unit(events::subscribe(kinds(arg))),
        "unsubscribe" => unit(events::unsubscribe()),
        "notify" => unit(
            Notification::new("Title")
                .body("Body")
                .urgency(Urgency::Critical)
                .show(),
        ),
        "status" => unit(
            Status::new("3 failed")
                .tooltip("tip")
                .action("other")
                .tone(Tone::Warning)
                .set("count"),
        ),
        "status-hide" => unit(ui::hide_status("count")),
        "status-undeclared" => unit(Status::new("x").set("nope")),
        "confirm" => res(
            Confirm::new("Sure?")
                .detail("detail")
                .accept_label("Yes")
                .destructive()
                .open(),
            |id| {
                PROMPT.with(|p| p.set(id));
                id.to_string()
            },
        ),
        "text" => res(TextPrompt::new("Name").initial("x").open(), |id| {
            PROMPT.with(|p| p.set(id));
            id.to_string()
        }),
        "pick" => res(
            Pick::new()
                .item(PickItem::new("a", "Alpha").detail("first"))
                .item(PickItem::new("b", "Beta").keywords("second"))
                .open(),
            |id| {
                PROMPT.with(|p| p.set(id));
                id.to_string()
            },
        ),
        "close-prompt" => unit(ui::close_prompt(PROMPT.with(Cell::get))),
        "panel-text" => unit(
            TextPanel::new("main", "Report")
                .text("line 1\nline 2")
                .button(Button::new("ok", "OK"))
                .show(),
        ),
        "panel-list" => unit(
            ListPanel::new("main", "Hosts")
                .row(Row::new("r1", "one").detail("d").group("g").badge("b"))
                .row(Row::new("r2", "two").tone(Tone::Error))
                .row_action(Button::new("open", "Open"))
                .button(Button::new("close", "Close"))
                .show(),
        ),
        "panel-form" => unit(
            FormPanel::new("main", "Form")
                .field(Field::text("name", "Name", "x").help("h"))
                .field(Field::secret("pw", "Password"))
                .field(Field::multiline("notes", "Notes", "a\nb"))
                .field(Field::toggle("on", "On", true))
                .field(Field::integer("n", "N", 5, 1, 9))
                .field(Field::choice("c", "C", "a", [("a", "A"), ("b", "B")]).error("e"))
                .button(Button::new("save", "Save"))
                .show(),
        ),
        "panel-undeclared" => unit(TextPanel::new("nope", "x").show()),
        "close-panel" => unit(ui::close_panel("main")),
        "choose-file" => res(
            ui::choose_file(FileDialogMode::Open, "Pick a file", Some("a.txt")),
            |id| id.to_string(),
        ),
        "files-bad" => res(files::read(999), |b| b.len().to_string()),
        "palette" => unit(palette::set(&[palette::entry(
            "other",
            Some("x"),
            "Other x",
        )])),
        "palette-foreign" => unit(palette::set(&[palette::entry(
            "dev.other.plugin.x",
            None,
            "foreign",
        )])),
        "storage" => {
            let lines = [
                ("set", unit(storage::set("k1", "v1"))),
                ("set2", unit(storage::set("k2", b"v2"))),
                ("get", res(storage::get_string("k1"), |v| o(&v).to_owned())),
                ("keys", res(storage::keys("k"), |v| v.join("|"))),
                ("delete", unit(storage::delete("k2"))),
                (
                    "get-missing",
                    res(storage::get_string("k2"), |v| o(&v).to_owned()),
                ),
                ("write", unit(storage::write_file("dir/a.txt", "one"))),
                ("append", unit(storage::append_file("dir/a.txt", "+two"))),
                (
                    "read",
                    res(storage::read_file("dir/a.txt"), |b| {
                        String::from_utf8_lossy(&b).into_owned()
                    }),
                ),
                ("list-root", res(storage::list_dir(""), |v| v.join("|"))),
                ("list-dir", res(storage::list_dir("dir"), |v| v.join("|"))),
                ("remove", unit(storage::remove("dir/a.txt"))),
                (
                    "read-missing",
                    res(storage::read_file("dir/a.txt"), |b| b.len().to_string()),
                ),
                (
                    "escape",
                    res(storage::read_file("../x"), |b| b.len().to_string()),
                ),
                ("bad-key", unit(storage::set("", "x"))),
            ];
            for (sub, r) in lines {
                emit(&format!("storage.{sub}"), &r);
            }
            "ok".into()
        }
        "secrets" => {
            emit("secrets.set", &unit(secrets::set("token", "s3cret")));
            emit(
                "secrets.get",
                &res(secrets::get("token"), |v| o(&v).to_owned()),
            );
            emit("secrets.delete", &unit(secrets::delete("token")));
            res(secrets::get("token"), |v| o(&v).to_owned())
        }
        "net" => res(
            net::Fetch::get(if arg.is_empty() {
                "https://api.example.com/x"
            } else {
                arg
            })
            .header("x-test", "1")
            .timeout_ms(5000)
            .send(),
            |r| {
                format!(
                    "{} {} {}",
                    r.status,
                    String::from_utf8_lossy(&r.body),
                    r.header("Content-Type").unwrap_or("-")
                )
            },
        ),
        "clip-write" => unit(clipboard::write_text("copied")),
        "clip-read" => res(clipboard::read_text(), |t| t),
        "timer" => res(timers::after(100), |id| id.to_string()),
        "timer-cancel" => res(timers::every(100), |id| {
            timers::cancel(id);
            id.to_string()
        }),
        "settings" => res(settings::get_all(), |s| {
            let raw =
                s.0.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("|");
            format!(
                "{raw} label={} limit={}",
                s.string("label").unwrap_or_default(),
                s.integer("limit").unwrap_or(-1)
            )
        }),
        "fail" => return Err("boom".into()),
        other => format!("unknown step {other}"),
    };
    emit(name, &out);
    Ok(())
}

struct Conformance;

impl Plugin for Conformance {
    fn activate(info: Activation) -> std::result::Result<(), String> {
        let mut granted = info.granted.clone();
        granted.sort();
        let restored = info
            .restored_state
            .as_ref()
            .map_or("-".into(), |s| String::from_utf8_lossy(s).into_owned());
        STATE.with(|s| *s.borrow_mut() = Some("conformance-state".into()));
        emit(
            "activate",
            &format!(
                "{} api={} granted={} restored={restored} has-notify={}",
                info.reason,
                info.api_version,
                granted.join(","),
                info.has("ui.notify")
            ),
        );
        Ok(())
    }

    fn deactivate() {
        emit("deactivate", "ok");
    }

    fn run_action(
        id: String,
        argument: Option<String>,
        context: ActionContext,
    ) -> std::result::Result<(), String> {
        let arg = argument.unwrap_or_default();
        match id.as_str() {
            "step" => {
                let (name, rest) = arg.split_once(':').unwrap_or((&arg, ""));
                step(name, rest)
            }
            "other" => {
                emit(
                    "other",
                    &format!(
                        "window={} pane={}",
                        context.window.map_or("-".into(), |w| w.to_string()),
                        context.pane.map_or("-".into(), |p| p.to_string())
                    ),
                );
                Ok(())
            }
            other => Err(format!("unknown action {other}")),
        }
    }

    fn on_events(batch: Vec<Event>) {
        for e in &batch {
            emit("event", &event(e));
        }
    }

    fn on_timer(id: u64) {
        emit("timer-fired", &id.to_string());
    }

    fn on_ui(e: UiEvent) {
        let s = match &e {
            UiEvent::Confirmed((id, yes)) => format!("confirmed {id} {yes}"),
            UiEvent::Text((id, t)) => format!("text {id} {t}"),
            UiEvent::Picked((id, item)) => format!("picked {id} {item}"),
            UiEvent::Cancelled(id) => format!("cancelled {id}"),
            UiEvent::Button((p, b)) => format!("button {p} {b}"),
            UiEvent::Row(r) => format!("row {} {} {}", r.panel, r.row, r.action),
            UiEvent::Submitted(f) => format!(
                "submitted {} {} {} name={}",
                f.panel,
                f.button,
                f.values
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("|"),
                f.value("name").unwrap_or("-")
            ),
            UiEvent::PanelClosed(p) => format!("panel-closed {p}"),
            UiEvent::FileChosen((id, handle)) => {
                emit(
                    "file-read",
                    &res(files::read(*handle), |b| {
                        String::from_utf8_lossy(&b).into_owned()
                    }),
                );
                emit("file-write", &unit(files::write(*handle, "written")));
                format!("file-chosen {id}")
            }
        };
        emit("ui", &s);
    }

    fn save_state() -> Option<Vec<u8>> {
        STATE.with(|s| s.borrow().clone().map(String::into_bytes))
    }
}

crabitty_plugin_sdk::export!(Conformance);
