//! Windows that are sessions of the session daemon from their
//! first frame (`[sessiond] default_persistent`): the `sessions` scenario.
//!
//! The parent test (`tests/smoke/sessions.rs`) starts a private service
//! (its socket in `<P>_SESSIOND_SOCKET`) and the child against it, with
//! the GUI's own session connector installed as the GUI executable
//! installs it. The child starts as the product does (the configuration in
//! the private config folder, no `--config`, no command), drives its
//! windows, runs the real command-line executable (`SMOKE_CLI`) against the
//! same service, and reports what it saw as `smoke <key> <value>` lines;
//! the parent judges them. JSON the commands print is reported as it came.
//!
//! `SMOKE_STEP` names what this run does:
//!
//! - `live`: the first window is a session; `ls`, `send`, `capture`, the
//!   shell's variables, new tabs and splits from the window and from the
//!   command line, a tab moved out, the question when something runs, an
//!   idle window that ends its session;
//! - `held`: the session's last shell exits with `shell.on_exit = "hold"`
//!   and a key closes the window;
//! - `fallback`: the service cannot be reached; the window is an ordinary
//!   window with the notice and a working shell;
//! - `plain`: new windows are not kept running; the first pane of each
//!   ordinary window carries the window's name;
//! - `seed`: builds a window of two tabs, one split in two, and ends as a
//!   crash does once its record holds it;
//! - `restored`: reports the windows a restore at the start brought back;
//!   with `SMOKE_CLOSE_IDLE=1` it then closes them as a person does, idle;
//! - `layout`: applies a layout file of two tabs and a split through the
//!   command line, and reports the window it opened;
//! - `moves`: a second session window; a tab running a program moves to
//!   it by "Move Tab to Window…", another one by a drop on its strip
//!   through the handlers GTK calls during a drag; `ls` before and after;
//! - `audit`: with the bundled audit log in the window and in the service,
//!   the window shows the audit log's status, its History tab lists a
//!   command of the session's pane with its stored output, and "Record This
//!   Pane" has the service record the pane: the status item counts it, the
//!   recording is in the service's data folder, redacted, without a line
//!   typed with echo off; the record list shows the pane's command and the
//!   recording's start and stop as the service's rows.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;

use crabitty_config::ActionRef;
use crabitty_core::LaunchOptions;
use crabitty_core::input::{Key, Modifiers, NamedKey};
use gtk4::prelude::*;

use super::super::app::App;
use super::super::window::Shell;
use super::super::{bridge, restore, waker};
use super::{Lines, Plan, grid, key_event, patient, say, sleep, wait};

/// The start of the scenario: the product's own. `None` for every other
/// scenario.
pub(crate) fn start(
    plan: &Plan,
    waker: &Arc<waker::GlibWaker>,
) -> Option<(LaunchOptions, bridge::Prepared, restore::Start)> {
    if plan.scenario != "sessions" {
        return None;
    }
    let options = LaunchOptions::default();
    let startup = crabitty_core::Startup::load(&options);
    let restore = restore::Start::decide(&options, &startup.config);
    let prepared = if restore.first.is_some() {
        bridge::prepare_blank(startup, waker.clone())
    } else {
        bridge::prepare_from(startup, &options, &[], waker.clone())
    };
    Some((options, prepared, restore))
}

/// Runs the command-line executable with `args`, off the main loop: its
/// exit code, standard output and standard error.
async fn cli(args: &[&str]) -> (i32, String, String) {
    let Some(bin) = std::env::var_os("SMOKE_CLI") else {
        return (-1, String::new(), "SMOKE_CLI is not set".into());
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    std::thread::spawn(move || {
        let out = Command::new(bin).args(&args).output();
        let _ = tx.send(match out {
            Ok(o) => (
                o.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&o.stdout).trim().to_owned(),
                String::from_utf8_lossy(&o.stderr).trim().to_owned(),
            ),
            Err(e) => (-1, String::new(), e.to_string()),
        });
    });
    loop {
        match rx.try_recv() {
            Ok(r) => return r,
            Err(std::sync::mpsc::TryRecvError::Empty) => sleep(20).await,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return (-1, String::new(), "the command's thread ended".into());
            }
        }
    }
}

/// `ls --json --panes`, on one line.
async fn ls() -> String {
    let (code, out, err) = cli(&["ls", "--json", "--panes"]).await;
    if code == 0 {
        out.replace('\n', " ")
    } else {
        format!("exit={code} {err}")
    }
}

/// Every number after `"key":` in `json`, in order (enough for the
/// waits; the parent reads the JSON itself).
/// A made-up secret the audit scenario prints (never a real one).
const SECRET: &str = "Zq7mWx3kPv9Lt";

/// The output of a recording's events joined, with escape sequences and
/// control strings taken out: the text a person reads.
fn recording_screen_text(cast: &str) -> String {
    let mut raw = Vec::new();
    for l in cast.lines().filter(|l| l.starts_with('[')) {
        // `[time, "o", "data"]`, as the audit log writes it.
        if let Some(i) = l.find(", \"o\", \"") {
            raw.extend_from_slice(json_string(&l[i + 8..]).as_bytes());
        }
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] != 0x1b {
            if raw[i] >= 0x20 || raw[i] == b'\n' {
                out.push(raw[i]);
            }
            i += 1;
            continue;
        }
        i += 1;
        match raw.get(i) {
            Some(b'[') => {
                i += 1;
                while i < raw.len() && !(0x40..=0x7e).contains(&raw[i]) {
                    i += 1;
                }
                i += 1;
            }
            Some(b']' | b'P' | b'X' | b'^' | b'_') => {
                while i < raw.len()
                    && raw[i] != 0x07
                    && !(raw[i] == 0x1b && raw.get(i + 1) == Some(&b'\\'))
                {
                    i += 1;
                }
                i += if raw.get(i) == Some(&0x07) { 1 } else { 2 };
            }
            _ => i += 1,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The JSON string literal at the start of `s` (after its opening
/// quote), decoded.
fn json_string(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    let mut pending: Option<u32> = None;
    while let Some(c) = it.next() {
        match c {
            '"' => break,
            '\\' => {
                let e = it.next().unwrap_or('\\');
                let ch = match e {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'u' => {
                        let hex: String = it.by_ref().take(4).collect();
                        let v = u32::from_str_radix(&hex, 16).unwrap_or(0xfffd);
                        if (0xd800..0xdc00).contains(&v) {
                            pending = Some(v);
                            continue;
                        }
                        let v = match pending.take() {
                            Some(h) if (0xdc00..0xe000).contains(&v) => {
                                0x10000 + ((h - 0xd800) << 10) + (v - 0xdc00)
                            }
                            _ => v,
                        };
                        char::from_u32(v).unwrap_or('\u{fffd}')
                    }
                    other => other,
                };
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out
}

fn numbers(json: &str, key: &str) -> Vec<u64> {
    let marker = format!("\"{key}\":");
    json.match_indices(&marker)
        .filter_map(|(at, _)| {
            let rest = json[at + marker.len()..].trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

/// The `<P>_*` variables of process `pid`, as `KEY=VALUE` joined by
/// spaces, sorted.
fn product_variables(pid: u64) -> String {
    let prefix = format!("{}_", crabitty_brand::ENV_PREFIX);
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return "unreadable".into();
    };
    let mut vars: Vec<String> = bytes
        .split(|b| *b == 0)
        .map(|v| String::from_utf8_lossy(v).into_owned())
        .filter(|v| v.starts_with(&prefix))
        .collect();
    vars.sort();
    if vars.is_empty() {
        "none".into()
    } else {
        vars.join(" ")
    }
}

fn perform(shell: &Rc<Shell>, action: &str) -> String {
    let Ok(a) = ActionRef::parse(action) else {
        return "not an action".into();
    };
    shell
        .with_term(|t, h| match t.perform(h, &a) {
            Ok(()) => "ok".to_owned(),
            Err(e) => e.to_string(),
        })
        .unwrap_or_else(|| "busy".into())
}

/// Types `text` and Enter into the focused pane through the window's own
/// input handling (a session window sends it to the service).
fn type_text(shell: &Rc<Shell>, text: &str) {
    for ch in text.chars() {
        key_event(shell, Key::Char(ch), Modifiers::NONE, &ch.to_string());
    }
    key_event(shell, Key::Named(NamedKey::Enter), Modifiers::NONE, "\r");
}

/// Tabs and panes a window shows.
fn shape(shell: &Rc<Shell>) -> (usize, usize) {
    shell
        .with_term(|t, _| {
            let tabs = t.tabs();
            let panes = tabs.iter().map(|tab| t.tab_panes(*tab).len()).sum();
            (tabs.len(), panes)
        })
        .unwrap_or((0, 0))
}

/// The session a window shows, by name (`None`: an ordinary window).
fn session_name(shell: &Rc<Shell>) -> Option<String> {
    shell
        .with_term(|t, _| t.session_info().map(|i| i.name))
        .flatten()
}

/// Whether a window shows a session whose first layout arrived.
fn laid_out(shell: &Rc<Shell>) -> bool {
    shell
        .with_term(|t, _| {
            t.is_session()
                && t.session_info().is_some_and(|i| {
                    matches!(
                        i.state,
                        crabitty_core::session::ConnectionState::Connected { .. }
                    )
                })
                && t.session_size().is_some()
        })
        .unwrap_or(false)
}

/// One line about a window: what it is, its shape, its notice.
fn describe(shell: &Rc<Shell>) -> String {
    let (tabs, panes) = shape(shell);
    shell
        .with_term(|t, _| {
            format!(
                "session={} auto={} kept={:?} name={} tabs={tabs} panes={panes} banner={}",
                t.is_session(),
                t.session_auto(),
                t.session_kept(),
                t.session_info().map(|i| i.name).unwrap_or_default(),
                t.banner().unwrap_or("none"),
            )
        })
        .unwrap_or_else(|| "busy".into())
}

/// Whether the question before a window closes is on screen.
fn question_open() -> bool {
    gtk4::Window::list_toplevels()
        .iter()
        .any(|w| w.widget_name() == "close-question" && w.is_visible())
}

/// The open, shown toplevel with this widget name.
fn toplevel(name: &str) -> Option<gtk4::Window> {
    gtk4::Window::list_toplevels()
        .into_iter()
        .filter(|w| w.widget_name() == name && w.is_visible())
        .find_map(|w| w.downcast::<gtk4::Window>().ok())
}

/// The widget named `name` under `w`.
fn widget_named(w: &gtk4::Widget, name: &str) -> Option<gtk4::Widget> {
    if w.widget_name() == name {
        return Some(w.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if let Some(found) = widget_named(&ch, name) {
            return Some(found);
        }
        c = ch.next_sibling();
    }
    None
}

/// The widget named `name` of the open dialog `dialog`.
fn in_dialog(dialog: &str, name: &str) -> Option<gtk4::Widget> {
    toplevel(dialog).and_then(|d| widget_named(d.upcast_ref(), name))
}

/// The close question's buttons that show, by name, in their order.
fn question_buttons() -> String {
    ["close-detach", "close-end", "close-all", "close-cancel"]
        .into_iter()
        .filter(|n| in_dialog("close-question", n).is_some_and(|b| b.is_visible()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The close question's list of other sessions as it reads now.
fn question_others() -> String {
    in_dialog("close-question", "close-others")
        .and_then(|l| l.downcast::<gtk4::Label>().ok())
        .map(|l| l.text().to_string())
        .unwrap_or_default()
}

/// Clicks the button `name` of the open dialog `dialog`.
fn press(dialog: &str, name: &str) -> bool {
    let Some(b) = in_dialog(dialog, name).and_then(|b| b.downcast::<gtk4::Button>().ok()) else {
        return false;
    };
    b.emit_clicked();
    true
}

/// Closes the question as its own close button does (Cancel).
fn cancel_question() {
    for w in gtk4::Window::list_toplevels() {
        if w.widget_name() == "close-question"
            && let Ok(w) = w.downcast::<gtk4::Window>()
        {
            w.close();
        }
    }
}

/// Whether the visible rows of a window hold a shell's prompt.
fn at_prompt(shell: &Rc<Shell>) -> bool {
    grid(shell)
        .iter()
        .any(|r| r.ends_with('$') || r.ends_with('#'))
}

struct Run {
    app: Rc<App>,
    lines: Lines,
}

/// The scenario of a `sessions` run.
pub(crate) fn scenario(shell: Rc<Shell>, _plan: Plan, lines: Lines) -> impl Future<Output = ()> {
    let app = shell.app();
    async move {
        let step = std::env::var("SMOKE_STEP").unwrap_or_default();
        say(&lines, "step", &step);
        let Some(app) = app else {
            say(&lines, "no_app", "");
            return;
        };
        let run = Run { app, lines };
        match step.as_str() {
            "live" => run.live(&shell).await,
            "held" => run.held(&shell).await,
            "fallback" => run.fallback(&shell).await,
            "plain" => run.plain(&shell).await,
            "seed" => run.seed(&shell).await,
            "restored" => run.restored().await,
            "layout" => run.layout(&shell).await,
            "audit" => run.audit(&shell).await,
            "moves" => run.moves(&shell).await,
            _ => run.leave(),
        }
    }
}

impl Run {
    fn say(&self, key: &str, value: impl std::fmt::Display) {
        say(&self.lines, key, value);
    }

    /// Closes every window without a question; the sessions stay in the
    /// service, which the parent ends.
    fn leave(&self) {
        self.say("exiting", "");
        self.close_windows();
    }

    fn close_windows(&self) {
        for s in self.app.shells() {
            s.with_term(|_, host| host.close(None));
        }
    }

    /// The first window is a session whose first layout arrived and whose
    /// shell shows its prompt.
    async fn ready(&self, shell: &Rc<Shell>) -> bool {
        let made = wait(patient(20), || laid_out(shell)).await;
        let prompt = made && wait(patient(20), || at_prompt(shell)).await;
        self.say("ready", format!("session={made} prompt={prompt}"));
        prompt
    }

    /// Waits until `ls` satisfies `cond`, and returns what it printed last.
    async fn ls_until(&self, cond: impl Fn(&str) -> bool) -> String {
        let mut last = String::new();
        for _ in 0..150 {
            last = ls().await;
            if cond(&last) {
                break;
            }
            sleep(200).await;
        }
        last
    }

    async fn live(&self, a: &Rc<Shell>) {
        self.say("window_a_start", describe(a));
        if let Some(why) = a
            .with_term(|t, _| t.fell_back_why().map(str::to_owned))
            .flatten()
        {
            self.say("window_a_fell_back", why);
        }
        if !self.ready(a).await {
            self.say("window_a_late", describe(a));
            return self.leave();
        }
        self.say("window_a", describe(a));
        let name = session_name(a).unwrap_or_default();
        let target = format!("={name}");

        // The window is under `sessions`, with its pane's process.
        let first = self.ls_until(|j| numbers(j, "pid").len() == 1).await;
        self.say("ls_first", &first);
        if let Some(pid) = numbers(&first, "pid").first() {
            self.say("pane_variables", product_variables(*pid));
        }

        // `send` types into it; `capture` reads it back; the window shows it.
        let (code, _, err) =
            cli(&["send", "-t", &target, "--enter", "echo", "sent-$((6*7))"]).await;
        self.say("send", format!("exit={code} {err}"));
        let shown = wait(patient(10), || {
            grid(a).iter().any(|r| r.trim() == "sent-42")
        })
        .await;
        self.say("send_shown", shown);
        let (code, out, err) =
            cli(&["capture", "-t", &target, "--screen", "--json", "--styled"]).await;
        self.say(
            "capture",
            format!("exit={code} {} {err}", out.replace('\n', " ")),
        );

        // A new tab and a split in the window appear in `positions`.
        self.say("window_new_tab", perform(a, "new_tab"));
        let after_tab = self
            .ls_until(|j| numbers(j, "tabs").first() == Some(&2))
            .await;
        self.say("ls_window_tab", &after_tab);
        self.say("window_split", perform(a, "split_right"));
        let after_split = self
            .ls_until(|j| numbers(j, "panes").first() == Some(&3))
            .await;
        self.say("ls_window_split", &after_split);

        // A new tab and a split from the command line appear in the window.
        let (code, out, err) = cli(&["new-tab", "-t", &target, "--json"]).await;
        self.say("cli_new_tab", format!("exit={code} {out} {err}"));
        let tabs = wait(patient(10), || shape(a).0 == 3).await;
        self.say("window_after_cli_tab", format!("{tabs} {:?}", shape(a)));
        let (code, out, err) = cli(&["split", "-t", &target, "--json"]).await;
        self.say("cli_split", format!("exit={code} {out} {err}"));
        let panes = wait(patient(10), || shape(a).1 == 5).await;
        self.say("window_after_cli_split", format!("{panes} {:?}", shape(a)));

        // A tab moved out: its program keeps running in a session of its
        // own, which a new window shows.
        let _ = wait(patient(10), || at_prompt(a)).await;
        type_text(a, "sleep 4242");
        let sleeping = self.ls_until(|j| j.contains("\"program\":\"sleep\"")).await;
        self.say("ls_before_move", &sleeping);
        self.say("move_tab", perform(a, "move_tab_to_new_window"));
        let moved = wait(patient(20), || {
            self.app.shells().len() == 2 && self.app.shells().iter().all(laid_out)
        })
        .await;
        let b = self.app.shells().into_iter().find(|s| !Rc::ptr_eq(s, a));
        self.say(
            "moved_window",
            format!(
                "{moved} {}",
                b.as_ref().map_or_else(|| "none".into(), describe)
            ),
        );
        self.say("window_a_after_move", describe(a));
        let after_move = self
            .ls_until(|j| numbers(j, "id").len() >= 2 && j.contains("\"program\":\"sleep\""))
            .await;
        self.say("ls_after_move", &after_move);

        // With something running, closing asks.
        let _ = wait(patient(10), || at_prompt(a)).await;
        type_text(a, "sleep 4343");
        let _ = self
            .ls_until(|j| j.matches("\"program\":\"sleep\"").count() >= 2)
            .await;
        sleep(500).await;
        a.window.close();
        let asked = wait(patient(10), question_open).await;
        self.say("busy_close_asks", asked);
        cancel_question();
        let _ = wait(patient(5), || !question_open()).await;
        self.say(
            "busy_close_kept",
            self.app.shells().iter().any(|s| Rc::ptr_eq(s, a)),
        );

        // A new window is a session too; closed while nothing runs, its
        // session ends without a question.
        self.say("new_window", perform(a, "new_window"));
        let c = wait(patient(20), || self.app.shells().len() == 3).await;
        let c = c
            .then(|| {
                self.app
                    .shells()
                    .into_iter()
                    .find(|s| !Rc::ptr_eq(s, a) && b.as_ref().is_none_or(|b| !Rc::ptr_eq(s, b)))
            })
            .flatten();
        let Some(c) = c else {
            self.say("window_c", "none");
            return self.leave();
        };
        let ready = wait(patient(20), || laid_out(&c) && at_prompt(&c)).await;
        self.say("window_c", format!("{ready} {}", describe(&c)));
        let c_name = session_name(&c).unwrap_or_default();
        self.say("window_c_name", &c_name);
        let listed = self
            .ls_until(|j| j.contains(&format!("\"name\":\"{c_name}\"")))
            .await;
        self.say("ls_with_c", &listed);
        sleep(500).await;
        // Closing asks also with nothing running: Detach, Close and Close
        // all, with the list of the other sessions arriving in the open
        // dialog. Close ends the session.
        c.window.close();
        let asked = wait(patient(10), question_open).await;
        self.say("idle_close_asks", asked);
        self.say("close_buttons", question_buttons());
        let listed = wait(patient(15), || {
            let t = question_others();
            !t.is_empty() && !t.starts_with("Looking")
        })
        .await;
        self.say(
            "close_others",
            format!("{listed} {}", question_others().replace('\n', "|")),
        );
        self.say("close_pressed", press("close-question", "close-end"));
        let gone = wait(patient(10), || {
            !self.app.shells().iter().any(|s| Rc::ptr_eq(s, &c))
        })
        .await;
        self.say("idle_window_closed", gone);
        let after = self
            .ls_until(|j| !j.contains(&format!("\"name\":\"{c_name}\"")))
            .await;
        self.say("ls_after_idle_close", &after);

        // Close all: a confirmation of its own, its button locked until
        // the list is known and the tick is set; then every session ends
        // and every window closes, which ends the run.
        self.say("end_all", perform(a, "session_end_all"));
        let open = wait(patient(10), || toplevel("close-all-question").is_some()).await;
        self.say("close_all_asks", open);
        let end = || {
            in_dialog("close-all-question", "close-all-end")
                .and_then(|b| b.downcast::<gtk4::Button>().ok())
        };
        let counted = wait(patient(15), || {
            end()
                .and_then(|b| b.label())
                .is_some_and(|l| l.chars().any(|c| c.is_ascii_digit()))
        })
        .await;
        let locked = end().is_some_and(|b| !b.is_sensitive());
        self.say("close_all_locked", format!("{counted} {locked}"));
        if let Some(t) = in_dialog("close-all-question", "close-all-tick")
            .and_then(|t| t.downcast::<gtk4::CheckButton>().ok())
        {
            t.set_active(true);
        }
        let unlocked = end().is_some_and(|b| b.is_sensitive());
        self.say("close_all_unlocked", unlocked);
        // The scenario's last step: the pressed button closes every
        // window, and the run ends with the last of them.
        self.say("exiting", "");
        let _ = std::io::stdout().flush();
        // A button that stayed locked ends nothing: the windows are closed
        // here instead of waiting for a close that will not come.
        if !unlocked || !press("close-all-question", "close-all-end") {
            self.close_windows();
        }
    }

    /// Tabs between two session windows of one session daemon: by the
    /// action, then by a drop (`smoke_drags.rs`); every program keeps
    /// running, as `ls` shows.
    async fn moves(&self, a: &Rc<Shell>) {
        use super::drags::{drag_out, drop_on_first_tab};
        if !self.ready(a).await {
            return self.leave();
        }
        // A second tab runs a program.
        self.say("moves_new_tab", perform(a, "new_tab"));
        let _ = wait(patient(10), || shape(a).0 == 2).await;
        let _ = wait(patient(10), || at_prompt(a)).await;
        type_text(a, "sleep 4242");
        let before = self.ls_until(|j| j.contains("\"program\":\"sleep\"")).await;
        self.say("moves_ls_before", &before);

        // A second window, a session of its own.
        self.say("moves_new_window", perform(a, "new_window"));
        let two = wait(patient(20), || {
            self.app.shells().len() == 2 && self.app.shells().iter().all(laid_out)
        })
        .await;
        let Some(b) = self.app.shells().into_iter().find(|s| !Rc::ptr_eq(s, a)) else {
            self.say("moves_window_b", "none");
            return self.leave();
        };
        let _ = wait(patient(20), || at_prompt(&b)).await;
        self.say("moves_window_a", describe(a));
        self.say("moves_window_b", format!("{two} {}", describe(&b)));

        // "Move Tab to Window…": the selected tab, with its program.
        self.say("moves_action", perform(a, "move_tab_to_window"));
        let moved = wait(patient(20), || shape(a).0 == 1 && shape(&b).0 == 2).await;
        self.say(
            "moves_after_action",
            format!("{moved} a=[{}] b=[{}]", describe(a), describe(&b)),
        );
        let after = self
            .ls_until(|j| j.contains("\"program\":\"sleep\"") && numbers(j, "tabs").contains(&2))
            .await;
        self.say("moves_ls_after_action", &after);

        // A drop on the other window's strip: another tab with a program.
        self.say("moves_new_tab_2", perform(a, "new_tab"));
        let _ = wait(patient(10), || shape(a).0 == 2).await;
        let _ = wait(patient(10), || at_prompt(a)).await;
        type_text(a, "sleep 4343");
        let _ = self
            .ls_until(|j| j.matches("\"program\":\"sleep\"").count() >= 2)
            .await;
        self.app.tab_drag.fake.set(true);
        drag_out(a);
        let (over, index, dropped) = drop_on_first_tab(&self.app, &b);
        let moved = wait(patient(20), || shape(a).0 == 1 && shape(&b).0 == 3).await;
        self.app.tab_drag.fake.set(false);
        self.say(
            "moves_after_drop",
            format!(
                "{moved} over={over} index={index:?} dropped={dropped} a=[{}] b=[{}]",
                describe(a),
                describe(&b)
            ),
        );
        let after = self
            .ls_until(|j| {
                j.matches("\"program\":\"sleep\"").count() >= 2 && numbers(j, "tabs").contains(&3)
            })
            .await;
        self.say("moves_ls_after_drop", &after);
        self.leave();
    }

    async fn held(&self, a: &Rc<Shell>) {
        if !self.ready(a).await {
            return self.leave();
        }
        let name = session_name(a).unwrap_or_default();
        type_text(a, "exit 3");
        // The session daemon was running before `shell.on_exit` was set to
        // hold: it takes the saved change and holds the pane itself, so the
        // session stays until the key.
        let ended = self
            .ls_until(|j| {
                j.contains(&format!("\"name\":\"{name}\"")) && j.contains("\"held\":true")
            })
            .await;
        self.say("ls_after_exit", &ended);
        sleep(1000).await;
        let held = self.app.shells().iter().any(|s| Rc::ptr_eq(s, a));
        self.say("held", format!("{held} {}", describe(a)));
        self.say("held_rows", grid(a).join("|"));
        self.say("exiting", "");
        key_event(a, Key::Char('q'), Modifiers::NONE, "q");
        // The last window closes and the main loop ends: the first
        // window's outcome (`closed_by_exit`) tells how.
        let _ = wait(patient(5), || self.app.shells().is_empty()).await;
    }

    async fn fallback(&self, a: &Rc<Shell>) {
        let plain = wait(patient(20), || {
            a.with_term(|t, _| !t.is_session() && t.banner().is_some())
                .unwrap_or(false)
        })
        .await;
        self.say("fallback", format!("{plain} {}", describe(a)));
        let prompt = wait(patient(20), || at_prompt(a)).await;
        self.say("fallback_prompt", prompt);
        type_text(a, "echo fell-$((6*7))");
        let shown = wait(patient(10), || {
            grid(a).iter().any(|r| r.trim() == "fell-42")
        })
        .await;
        self.say("fallback_shell", shown);
        let pid = a
            .with_term(|t, _| t.pane_by_id(t.focused_pane())?.process_id())
            .flatten();
        let window = a.with_term(|t, _| t.window_name().to_owned());
        self.say(
            "fallback_variables",
            format!(
                "window={} {}",
                window.unwrap_or_default(),
                pid.map_or_else(|| "no pid".into(), |p| product_variables(u64::from(p)))
            ),
        );
        self.leave();
    }

    async fn plain(&self, a: &Rc<Shell>) {
        let prompt = wait(patient(20), || at_prompt(a)).await;
        self.say("prompt", prompt);
        self.say("new_window", perform(a, "new_window"));
        let two = wait(patient(20), || {
            self.app.shells().len() == 2 && self.app.shells().iter().all(at_prompt)
        })
        .await;
        self.say("two_windows", two);
        for (i, s) in self.app.shells().iter().enumerate() {
            let (name, pid) = s
                .with_term(|t, _| {
                    let tab = t.tabs().into_iter().next();
                    let first = tab.and_then(|tab| t.tab_panes(tab).into_iter().next());
                    let pid = first.and_then(|p| t.pane_by_id(p)?.process_id());
                    (t.window_name().to_owned(), pid)
                })
                .unwrap_or_default();
            self.say(
                &format!("plain_window_{i}"),
                format!(
                    "name={name} {}",
                    pid.map_or_else(|| "no pid".into(), |p| product_variables(u64::from(p)))
                ),
            );
        }
        // The single-instance listener serves after the first frame.
        let mut listed = String::new();
        for _ in 0..50 {
            listed = ls().await;
            if numbers(&listed, "panes").len() >= 2 {
                break;
            }
            sleep(200).await;
        }
        self.say("ls_plain", listed);
        self.leave();
    }

    /// Builds two tabs, the first split in two, and ends as a crash does
    /// once the record on the disk holds three panes.
    async fn seed(&self, a: &Rc<Shell>) {
        let session = std::env::var("SMOKE_SEED_SESSION").is_ok_and(|v| v == "1");
        let ready = if session {
            self.ready(a).await
        } else {
            wait(patient(20), || at_prompt(a)).await
        };
        self.say("seed_ready", format!("{ready} {}", describe(a)));
        self.say("seed_split", perform(a, "split_right"));
        let _ = wait(patient(10), || shape(a).1 == 2).await;
        self.say("seed_tab", perform(a, "new_tab"));
        let built = wait(patient(10), || shape(a) == (2, 3)).await;
        self.say("seed_built", format!("{built} {}", describe(a)));
        if std::env::var_os("SMOKE_SEED_TEXT").is_some() {
            // Something to keep in every pane, and time for the store.
            type_text(a, "echo kept-text-line");
            let saved = wait(patient(30), || kept_files() > 0).await;
            self.say("seed_text", format!("{saved} files={}", kept_files()));
        }
        // A window that is a session is recorded with its session's stamp
        // once the window knows it.
        let recorded = wait(patient(20), || {
            record_panes() == Some(3) && (!session || record_stamped())
        })
        .await;
        self.say("seed_recorded", format!("{recorded} {:?}", record_panes()));
        if session {
            self.say("seed_session", session_name(a).unwrap_or_default());
        }
        self.say("crash", "now");
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let _ = Command::new("kill")
            .args(["-KILL", &std::process::id().to_string()])
            .status();
    }

    async fn restored(&self) {
        // What the windows are while the restore runs (for a run whose
        // windows close early).
        let mut last = String::new();
        for _ in 0..100 {
            let now: Vec<String> = self.app.shells().iter().map(describe).collect();
            let now = format!("{} {}", now.len(), now.join(" | "));
            if now != last {
                self.say("restore_seen", &now);
                last = now;
            }
            if self.app.shells().is_empty() || !self.app.restore.busy() {
                break;
            }
            sleep(10).await;
        }
        // The restore opens its windows one at a time after the first
        // frame, and closes the start's own window when nothing was done
        // in it.
        let settled =
            wait(patient(30), || {
                !self.app.restore.busy()
                    && self.app.shells().iter().all(|s| {
                        s.with_term(|t, _| !t.is_session()).unwrap_or(false) || laid_out(s)
                    })
            })
            .await;
        sleep(1500).await;
        // The start's own window ends the session that came with it
        // before it goes: that takes a moment more on a busy machine.
        let _ = wait(patient(20), || {
            !self
                .app
                .shells()
                .iter()
                .any(|s| s.with_term(|t, _| t.going_away()).unwrap_or(false))
        })
        .await;
        self.say("restore_settled", settled);
        for (i, s) in self.app.shells().iter().enumerate() {
            let _ = wait(patient(10), || at_prompt(s)).await;
            self.say(&format!("restored_{i}"), describe(s));
            self.say(&format!("restored_{i}_rows"), grid(s).join("|"));
        }
        self.say("ls_restored", ls().await);
        if std::env::var("SMOKE_CLOSE_IDLE").is_ok_and(|v| v == "1") {
            // Closed as a person closes them, with nothing running: the
            // last one ends the run.
            self.say("closing_idle", self.app.shells().len());
            let _ = std::io::stdout().flush();
            for s in self.app.shells() {
                s.window.close();
            }
            return;
        }
        self.leave();
    }

    async fn audit(&self, a: &Rc<Shell>) {
        use super::bundled::{AUDIT, history, listed, segment};
        if !self.ready(a).await {
            return self.leave();
        }
        let entry = wait(patient(20), || listed(a, &format!("{AUDIT}.show"))).await;
        let pill = wait(patient(20), || segment(a, AUDIT).is_some()).await;
        self.say(
            "audit_pill",
            format!("entry={entry} pill={pill} {:?}", segment(a, AUDIT)),
        );
        let marker = format!("audit-session-{}", std::process::id());
        type_text(a, &format!("echo {marker}"));
        let _ = wait(patient(10), || {
            grid(a).iter().filter(|r| r.contains(&marker)).count() >= 2
        })
        .await;
        // The service's instance stores the command when it ends, in its
        // own data folder.
        let service_data = format!("data{}", crabitty_plugin_host::remote::DAEMON_SUFFIX);
        // A command's record is written when the pane's next command
        // starts or two seconds after its end (its output waits for the
        // next command line): waited for, not only its start record.
        let stored = wait(patient(10), || {
            super::bundled::command_record(&service_data, &marker)
        })
        .await;
        let name = session_name(a).unwrap_or_default();
        let (code, out, err) = cli(&["commands", "-t", &format!("={name}"), "--json"]).await;
        self.say(
            "audit_stored",
            format!(
                "{stored} commands: exit={code} {} {err}",
                out.replace('\n', " ")
            ),
        );
        self.say("audit_history", history(a, &marker).await);
        // "Record This Pane": the service's instance records the session
        // pane, asked by the window's; the status item counts it.
        let recording =
            |a: &Rc<Shell>| segment(a, AUDIT).is_some_and(|s| s.contains("Recording 1 pane"));
        let before = segment(a, AUDIT);
        let record = perform(a, &format!("{AUDIT}.record"));
        let on = wait(patient(10), || recording(a)).await;
        self.say(
            "audit_record",
            format!(
                "{record} on={on} before={before:?} after={:?} {}",
                segment(a, AUDIT),
                describe(a)
            ),
        );
        // A line typed with echo off (a password at a prompt), then output
        // with a secret the rules know.
        let pid = std::process::id();
        let typed = format!("typed-secret-{pid}");
        let out = format!("recorded-out-{pid}");
        type_text(a, "read -rs -p 'pass: ' typed; echo");
        let _ = wait(patient(10), || grid(a).iter().any(|r| r.contains("pass:"))).await;
        type_text(a, &typed);
        type_text(a, &format!("echo {out} PASSWORD={SECRET}"));
        let _ = wait(patient(10), || {
            grid(a).iter().filter(|r| r.contains(&out)).count() >= 2
        })
        .await;
        let shown = grid(a).iter().any(|r| r.contains(&typed));
        let again = perform(a, &format!("{AUDIT}.record"));
        let off = wait(patient(10), || !recording(a)).await;
        self.say(
            "audit_record_off",
            format!("{again} off={off} after={:?}", segment(a, AUDIT)),
        );
        // The recording on the disk: in the service's data folder, not the
        // window's; the output there, redacted; what was typed, never.
        let _ = wait(patient(10), || {
            super::bundled::audit_recordings_in(&service_data)
                .iter()
                .any(|(_, t)| t.contains(&out))
        })
        .await;
        let casts = super::bundled::audit_recordings_in(&service_data);
        let all: String = casts.iter().map(|(_, t)| t.as_str()).collect();
        // Each event is `[time, "code", "data"]`.
        let codes: std::collections::BTreeSet<String> = all
            .lines()
            .filter(|l| l.starts_with('['))
            .filter_map(|l| l.split(", \"").nth(1))
            .filter_map(|r| r.split('"').next().map(str::to_owned))
            .collect();
        // The secret, judged in every line of the recording and in its
        // output as a person reads it (every output event joined, escape
        // sequences taken out): neither the line the program printed nor
        // the echo of the command line as it was typed (one write per key,
        // between the shell's own escape sequences) may hold any part of
        // it four characters or longer.
        let lines = all.lines().filter(|l| l.contains(SECRET)).count();
        let screen = recording_screen_text(&all);
        let chars: Vec<char> = SECRET.chars().collect();
        let pieces = chars
            .windows(4)
            .filter(|w| screen.contains(&w.iter().collect::<String>()))
            .count();
        self.say(
            "audit_recording_secret",
            format!("lines={lines} pieces={pieces}"),
        );
        // When a piece got through, the recording's events in full (the
        // secret is a made-up string), so the bytes can be read in the log.
        if lines + pieces > 0 {
            for (i, l) in all.lines().enumerate() {
                self.say(&format!("audit_recording_event_{i:03}"), l);
            }
        }
        self.say(
            "audit_recording",
            format!(
                "files={} output={} typed={} shown={shown} redacted={} output_only={} window_files={} codes={}",
                casts.len(),
                all.contains(&out),
                all.contains(&typed),
                all.contains("[REDACTED"),
                !codes.is_empty() && codes.iter().all(|c| matches!(c.as_str(), "o" | "r" | "m")),
                super::bundled::audit_recordings_in("data").len(),
                codes.into_iter().collect::<Vec<_>>().join(""),
            ),
        );
        // The service's log holds the recording's records.
        let log = super::bundled::audit_log_text_in(&service_data);
        self.say(
            "audit_recording_log",
            format!(
                "start={} stop={}",
                log.matches("\"kind\":\"recording\",\"event\":\"start\"")
                    .count(),
                log.matches("\"kind\":\"recording\",\"event\":\"stop\"")
                    .count(),
            ),
        );
        // The History tab finds the command that ran while recording, with
        // its stored output.
        let _ = wait(patient(10), || {
            super::bundled::command_record(&service_data, &out)
        })
        .await;
        self.say("audit_history_recorded", history(a, &out).await);
        // The record list of this session window shows the service's rows
        // with the window's own: the command run while recording and the
        // recording's start and stop, marked as the service's.
        self.say("audit_list", record_list(a, &out).await);
        self.leave();
    }

    async fn layout(&self, a: &Rc<Shell>) {
        if !self.ready(a).await {
            return self.leave();
        }
        let file = std::env::var("SMOKE_LAYOUT").unwrap_or_default();
        let (code, out, err) = cli(&["layout", "apply", &file, "--json"]).await;
        self.say("layout_apply", format!("exit={code} {out} {err}"));
        let two = wait(patient(20), || self.app.shells().len() == 2).await;
        let b = self.app.shells().into_iter().find(|s| !Rc::ptr_eq(s, a));
        if let Some(b) = &b {
            let _ = wait(patient(20), || laid_out(b) && shape(b) == (2, 3)).await;
        }
        self.say(
            "layout_window",
            format!(
                "{two} {}",
                b.as_ref().map_or_else(|| "none".into(), describe)
            ),
        );
        self.say("ls_layout", ls().await);
        self.leave();
    }
}

/// Files of kept text in the state folder.
/// "Audit Log: Open the Record List" in a session window: whether the list
/// shows the service's row of the command `echo <marker>…` and the rows of
/// a recording's start and stop, each marked as the service's (its id and
/// its first badge, "session daemon"); whether the line about the
/// service's part is still there. Closes the list again.
async fn record_list(a: &Rc<Shell>, marker: &str) -> String {
    use super::bundled::AUDIT;
    use crabitty_core::plugins::PanelRow;
    let Some(app) = a.app() else {
        return "no app".into();
    };
    let ran = perform(a, &format!("{AUDIT}.list"));
    let rows = || {
        app.panels
            .borrow()
            .get(AUDIT, "log")
            .map(|p| p.rows())
            .unwrap_or_default()
    };
    let command = format!("echo {marker}");
    let service = |r: &PanelRow| {
        r.id.starts_with("service|")
            && r.badges.first().map(String::as_str) == Some("session daemon")
    };
    let seen = |rows: &[PanelRow]| {
        let has = |f: &dyn Fn(&PanelRow) -> bool| rows.iter().any(|r| service(r) && f(r));
        (
            has(&|r| r.title.starts_with(&command)),
            has(&|r| r.title.starts_with("Recording of pane") && r.title.ends_with(" started")),
            has(&|r| r.title.starts_with("Recording of pane") && r.title.ends_with(" stopped")),
        )
    };
    let all = wait(patient(20), || {
        let s = seen(&rows());
        s.0 && s.1 && s.2
    })
    .await;
    let shown = rows();
    let (cmd, start, stop) = seen(&shown);
    let state_line = shown.iter().any(|r| r.id == "service-state");
    // What the list showed instead, when a row did not come.
    let diag = if all {
        String::new()
    } else {
        format!(
            " rows={}",
            shown
                .iter()
                .take(12)
                .map(|r| format!("{}:{}:{:?}", r.id, r.title, r.badges))
                .collect::<Vec<_>>()
                .join("|")
        )
    };
    // Taken out of the registry first: closing the window updates it.
    let panel = app.panels.borrow().get(AUDIT, "log");
    if let Some(p) = panel {
        p.window.close();
    }
    format!("ran={ran} command={cmd} start={start} stop={stop} state_line={state_line}{diag}")
}

fn kept_files() -> usize {
    let Some(dirs) = crabitty_config::dirs::AppDirs::from_env() else {
        return 0;
    };
    std::fs::read_dir(dirs.state.join(crabitty_core::kept_text::FOLDER))
        .map(|d| d.flatten().count())
        .unwrap_or(0)
}

/// Whether this process's record on the disk holds a window that is a
/// session only because new windows are kept running, with its session's
/// stamp.
fn record_stamped() -> bool {
    use crabitty_core::window_registry::{WindowKind, decode, store};
    let Some(dirs) = crabitty_config::dirs::AppDirs::from_env() else {
        return false;
    };
    let Ok(d) = std::fs::read_dir(dirs.state.join(store::FOLDER)) else {
        return false;
    };
    d.flatten().any(|e| {
        std::fs::read(e.path())
            .ok()
            .and_then(|b| decode(&b).ok())
            .is_some_and(|doc| {
                doc.windows
                    .iter()
                    .any(|w| matches!(w.kind, WindowKind::DefaultSession { stamp: Some(_), .. }))
            })
    })
}

/// The panes this process's record on the disk holds, over all its
/// windows.
fn record_panes() -> Option<usize> {
    use crabitty_core::window_registry::{WindowKind, decode, store};
    let dirs = crabitty_config::dirs::AppDirs::from_env()?;
    let folder: PathBuf = dirs.state.join(store::FOLDER);
    let mut most = None;
    for e in std::fs::read_dir(folder).ok()?.flatten() {
        let Ok(bytes) = std::fs::read(e.path()) else {
            continue;
        };
        let Ok(doc) = decode(&bytes) else { continue };
        let panes: usize = doc
            .windows
            .iter()
            .map(|w| match &w.kind {
                WindowKind::Plain { panes, .. } | WindowKind::DefaultSession { panes, .. } => {
                    panes.len()
                }
                _ => 0,
            })
            .sum();
        most = most.max(Some(panes));
    }
    most
}
