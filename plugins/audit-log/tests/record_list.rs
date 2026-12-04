//! The record list in a window that is a session of the background session
//! service, in-process: a window's instance of the plugin and the service's
//! instance, the `audit` channel between them carried by the test. The list
//! shows the service's rows with the window's own in time order, marked as
//! the service's; it is usable while they load and says why when they
//! cannot be read; details, verify and export do what they can for them.

mod common;

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crabitty_plugin_audit_log::proto::{self, Code, Reply, Request};
use crabitty_plugin_audit_log::remote::SERVICE_TOO_OLD;
use crabitty_plugin_audit_log::service::{
    EXPORT_NO_SERVICE_OUTPUT, EXPORT_NOT_SERVICE, EXPORT_SERVICE, EXPORT_SERVICE_TOO_OLD, Host,
    SERVICE_LOADING, SERVICE_NO_ANSWER, SERVICE_NOT_SHOWN, SERVICE_ROW, SERVICE_STATE_ROW, Service,
};
use crabitty_plugin_audit_log::wit::{self, Event, ListRow, Tone, UiEvent};
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::remote::{
    ChannelEvent, ChannelOpened, ChannelPeer, ClientRole, PaneDetails, names,
};
use crabitty_plugin_rpc::value::{Bytes, Reader, Value};

/// The pane of the window that is a session pane.
const SESSION_PANE: u64 = 1;
/// A pane of the window that is its own.
const OWN_PANE: u64 = 2;

/// What the service's side does with the window's channel.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Svc {
    /// Answers as the service's instance does.
    Answers,
    /// Is not running: the channel cannot be opened.
    NotRunning,
    /// Answers `Hello`, and `unsupported` to `Records` (an older service).
    Older,
    /// Takes the channel and never answers anything after `Hello`.
    Silent,
}

/// A host for either instance: every call remembered; the window's side
/// has panes, panels and the channel to the service.
#[derive(Default)]
struct Fake {
    window: bool,
    secrets: BTreeMap<String, String>,
    timers: BTreeMap<u64, u32>,
    next_timer: u64,
    /// List panels shown: (title, rows, button ids).
    lists: Vec<(String, Vec<ListRow>, Vec<String>)>,
    /// Text panels shown: (panel, text).
    texts: Vec<(String, String)>,
    notes: Vec<String>,
    /// Channels opened (window side).
    opened: VecDeque<u64>,
    /// Messages sent: (channel, bytes).
    sent: VecDeque<(u64, Vec<u8>)>,
    not_running: bool,
    /// The window is not linked to its session yet: no pane is a session
    /// pane.
    unlinked: bool,
    next_chan: u64,
    written: Vec<Vec<u8>>,
}

impl Fake {
    fn fast_timer(&self) -> Option<u64> {
        self.timers
            .iter()
            .find(|(_, d)| **d == 100)
            .map(|(id, _)| *id)
    }
}

fn read_list(args: &[u8]) -> (String, Vec<ListRow>, Vec<String>) {
    let mut r = Reader::new(args);
    let _panel = r.string().unwrap();
    let _window = Option::<u64>::decode(&mut r).unwrap();
    let title = r.string().unwrap();
    let n = r.len(1).unwrap();
    let mut rows = Vec::new();
    for _ in 0..n {
        let id = r.string().unwrap();
        let title = r.string().unwrap();
        let detail = Option::<String>::decode(&mut r).unwrap();
        let group = Option::<String>::decode(&mut r).unwrap();
        let badges = Vec::<String>::decode(&mut r).unwrap();
        let tone = match r.case(4).unwrap() {
            0 => Tone::Normal,
            1 => Tone::Accent,
            2 => Tone::Warning,
            _ => Tone::Error,
        };
        rows.push(ListRow {
            id,
            title,
            detail,
            group,
            badges,
            tone,
        });
    }
    let mut buttons = Vec::new();
    for _ in 0..2 {
        let n = r.len(1).unwrap();
        for _ in 0..n {
            let id = r.string().unwrap();
            let _label = r.string().unwrap();
            let _tone = r.case(4).unwrap();
            buttons.push(id);
        }
    }
    (title, rows, buttons)
}

impl Host for Fake {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let ok = || Ok::<(), WitError>(()).to_bytes();
        Ok(match name {
            // Only the window shows things: the service's host has no UI.
            n if n.starts_with("ui.") && !self.window => {
                Err::<(), WitError>(WitError::Unsupported("no ui here".into())).to_bytes()
            }
            "ui.show-list-panel" => {
                self.lists.push(read_list(args));
                ok()
            }
            "ui.show-text-panel" => {
                let mut r = Reader::new(args);
                let panel = r.string().unwrap();
                let _ = Option::<u64>::decode(&mut r).unwrap();
                let _title = r.string().unwrap();
                let text = r.string().unwrap();
                self.texts.push((panel, text));
                ok()
            }
            "ui.notify" => {
                let mut r = Reader::new(args);
                let _title = r.string().unwrap();
                let body = r.string().unwrap();
                self.notes.push(body);
                ok()
            }
            "ui.choose-file" => Ok::<u64, WitError>(77).to_bytes(),
            "files.write" => {
                let (_, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                self.written.push(b);
                ok()
            }
            "secrets.get" => {
                let n = String::from_bytes(args).unwrap();
                Ok::<Option<String>, WitError>(self.secrets.get(&n).cloned()).to_bytes()
            }
            "secrets.set" => {
                let (n, v) = <(String, String)>::from_bytes(args).unwrap();
                self.secrets.insert(n, v);
                ok()
            }
            "settings.get-all" => {
                let mut w = vec![0u8];
                wit::encode_key_values(&[], &mut w);
                w
            }
            "timers.start" => {
                let (d, _) = <(u32, bool)>::from_bytes(args).unwrap();
                self.next_timer += 1;
                self.timers.insert(self.next_timer, d);
                Ok::<u64, WitError>(self.next_timer).to_bytes()
            }
            "timers.cancel" => {
                let (id,) = <(u64,)>::from_bytes(args).unwrap();
                self.timers.remove(&id);
                Vec::new()
            }
            n if n == names::SESSIONS_PANE_INFO2 && self.window => {
                let (pane,) = <(u64,)>::from_bytes(args).unwrap();
                Ok::<PaneDetails, WitError>(PaneDetails {
                    info: Default::default(),
                    session: (pane == SESSION_PANE && !self.unlinked).then_some(5),
                    host: None,
                    pid: None,
                })
                .to_bytes()
            }
            "channels3.open-host" => {
                if self.not_running {
                    return Ok(Err::<u64, WitError>(WitError::Other(
                        "The background session service is not running.".into(),
                    ))
                    .to_bytes());
                }
                self.next_chan += 1;
                let c = 900 + self.next_chan;
                self.opened.push_back(c);
                Ok::<u64, WitError>(c).to_bytes()
            }
            n if n == names::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                self.sent.push_back((c, b));
                ok()
            }
            "channels3.close-detail" => None::<String>.to_bytes(),
            _ => ok(),
        })
    }
}

/// The window's instance and the service's, with their hosts.
struct Pair {
    win: Service,
    wh: Fake,
    svc: Service,
    sh: Fake,
    mode: Svc,
    _dirs: (std::path::PathBuf, std::path::PathBuf),
}

fn command(pane: u64, line: &str, at: u64, exit: i32) -> Event {
    Event::CommandFinished(wit::Command {
        pane,
        command_line: Some(line.to_owned()),
        started: Some(at),
        finished: at + 5,
        exit_code: Some(exit),
        ..Default::default()
    })
}

fn pair(tag: &str, mode: Svc, session_window: bool) -> Pair {
    pair_waiting(tag, mode, session_window, Duration::from_secs(10))
}

fn pair_waiting(tag: &str, mode: Svc, session_window: bool, wait: Duration) -> Pair {
    let wdir = common::temp_dir(&format!("{tag}-w"));
    let sdir = common::temp_dir(&format!("{tag}-s"));
    let mut wh = Fake {
        window: true,
        not_running: mode == Svc::NotRunning,
        ..Fake::default()
    };
    let mut sh = Fake::default();
    let mut win = Service::new(&wdir).with_service_wait(wait);
    let mut svc = Service::new(&sdir);
    win.handle(&mut wh, "guest.activate", &common::activation());
    svc.handle(&mut sh, "guest.activate", &common::activation());
    if session_window {
        let opened = [Event::PaneOpened(wit::PaneInfo {
            id: SESSION_PANE,
            ..Default::default()
        })];
        win.handle(&mut wh, "guest.on-events", &wit::encode_batch(&opened));
    }
    // The list sorts by the time a record was written: the service's
    // session pane ran a command, the window's own pane one, then the
    // service's another (its session pane's commands are the service's to
    // log, never the window's).
    let pause = || std::thread::sleep(Duration::from_millis(20));
    pause();
    let first = [command(7, "make service-first", common::T0 + 100, 0)];
    svc.handle(&mut sh, "guest.on-events", &wit::encode_batch(&first));
    pause();
    let own = [command(OWN_PANE, "make window-own", common::T0 + 200, 0)];
    win.handle(&mut wh, "guest.on-events", &wit::encode_batch(&own));
    pause();
    let second = [command(7, "make service-second", common::T0 + 300, 2)];
    svc.handle(&mut sh, "guest.on-events", &wit::encode_batch(&second));
    Pair {
        win,
        wh,
        svc,
        sh,
        mode,
        _dirs: (wdir, sdir),
    }
}

impl Pair {
    /// Carries what waits between the two, and ticks both fast timers,
    /// once.
    fn step(&mut self) {
        while let Some(c) = self.wh.opened.pop_front() {
            if self.mode != Svc::Older {
                self.svc.handle(
                    &mut self.sh,
                    names::ON_CHANNEL_PEER,
                    &(ChannelPeer {
                        chan: c,
                        admin: true,
                    },)
                        .to_bytes(),
                );
                self.svc.handle(
                    &mut self.sh,
                    names::ON_CHANNEL,
                    &(ChannelEvent::Opened(ChannelOpened {
                        chan: c,
                        client: 9,
                        role: ClientRole::ReadWrite,
                        name: "audit".into(),
                    }),)
                        .to_bytes(),
                );
            }
            self.win.handle(
                &mut self.wh,
                names::ON_CHANNEL,
                &(ChannelEvent::Opened(ChannelOpened {
                    chan: c,
                    client: 0,
                    role: ClientRole::ReadWrite,
                    name: "audit".into(),
                }),)
                    .to_bytes(),
            );
        }
        while let Some((c, m)) = self.wh.sent.pop_front() {
            let (id, req) = proto::decode_request(&m).expect("the window sends requests");
            let answer = |r: &Reply| ChannelEvent::Data(c, proto::encode_reply(id, r));
            match (self.mode, &req) {
                (Svc::Answers, _) => {
                    self.svc.handle(
                        &mut self.sh,
                        names::ON_CHANNEL,
                        &(ChannelEvent::Data(c, m),).to_bytes(),
                    );
                }
                (Svc::Older | Svc::Silent, Request::Hello(_)) => {
                    let h = Reply::Hello(proto::HelloInfo {
                        proto: 1,
                        plugin_version: "0.1.0".into(),
                        ..Default::default()
                    });
                    self.win
                        .handle(&mut self.wh, names::ON_CHANNEL, &(answer(&h),).to_bytes());
                }
                (Svc::Older, _) => {
                    let e =
                        Reply::Error(Code::Unsupported, "This request is not known here.".into());
                    self.win
                        .handle(&mut self.wh, names::ON_CHANNEL, &(answer(&e),).to_bytes());
                }
                (Svc::Silent | Svc::NotRunning, _) => {}
            }
        }
        if let Some(t) = self.sh.fast_timer() {
            self.svc
                .handle(&mut self.sh, "guest.on-timer", &t.to_bytes());
        }
        while let Some((c, m)) = self.sh.sent.pop_front() {
            self.win.handle(
                &mut self.wh,
                names::ON_CHANNEL,
                &(ChannelEvent::Data(c, m),).to_bytes(),
            );
        }
        if let Some(t) = self.wh.fast_timer() {
            self.win
                .handle(&mut self.wh, "guest.on-timer", &t.to_bytes());
        }
    }

    /// Steps until `done` (at most 20 s).
    fn until(&mut self, done: impl Fn(&Fake) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done(&self.wh) {
            assert!(Instant::now() < end, "not in time");
            self.step();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn action(&mut self, name: &str) {
        let args = (
            name.to_owned(),
            None::<String>,
            crabitty_plugin_rpc::api::ActionContext::default(),
        )
            .to_bytes();
        self.win.handle(&mut self.wh, "guest.run-action", &args);
    }

    fn ui(&mut self, e: UiEvent) {
        self.win.handle(&mut self.wh, "guest.on-ui", &e.to_bytes());
    }

    fn last_list(&self) -> &(String, Vec<ListRow>, Vec<String>) {
        self.wh.lists.last().expect("a list was shown")
    }
}

fn titles(rows: &[ListRow]) -> Vec<&str> {
    rows.iter().map(|r| r.title.as_str()).collect()
}

/// The list's final page: no line about the service waits.
fn settled(h: &Fake) -> bool {
    h.lists
        .last()
        .is_some_and(|(_, rows, _)| rows.first().is_some_and(|r| r.title != SERVICE_LOADING))
}

#[test]
fn a_session_window_lists_the_service_records_with_its_own_in_time_order() {
    let mut p = pair("rl-merge", Svc::Answers, true);
    p.action("list");
    // Shown at once: the line that the service's part loads, and the
    // window's own rows, with no older page offered yet.
    let (_, first, buttons) = p.wh.lists[0].clone();
    assert_eq!(first[0].id, SERVICE_STATE_ROW);
    assert_eq!(first[0].title, SERVICE_LOADING);
    assert!(titles(&first).contains(&"make window-own"), "{first:?}");
    assert!(!buttons.contains(&"older".to_owned()));
    p.until(settled);
    let (title, rows, _) = p.last_list().clone();
    let commands: Vec<&ListRow> = rows
        .iter()
        .filter(|r| r.title.starts_with("make "))
        .collect();
    // Newest first: the service's second command, the window's own, the
    // service's first.
    assert_eq!(
        commands
            .iter()
            .map(|r| r.title.as_str())
            .collect::<Vec<_>>(),
        [
            "make service-second",
            "make window-own",
            "make service-first"
        ],
        "{rows:?}"
    );
    for r in &commands {
        let service = r.title.starts_with("make service");
        assert_eq!(r.id.starts_with(SERVICE_ROW), service, "{r:?}");
        // Marked as the History tab marks the service's rows, first so the
        // window's four badges keep it.
        assert_eq!(
            r.badges.first().map(String::as_str) == Some("session service"),
            service,
            "{r:?}"
        );
    }
    // The service's failed command keeps its own badge and tone.
    assert!(commands[0].badges.contains(&"Exit 2".to_owned()));
    assert_eq!(commands[0].tone, Tone::Error);
    // No line about the service once its rows are in; the title counts
    // the rows of both logs.
    assert!(rows.iter().all(|r| r.id != SERVICE_STATE_ROW));
    assert!(
        title.starts_with(&format!("Audit log, {} rows", rows.len())),
        "{title}"
    );
    // Nothing was written into the service's log by the list but the
    // channel's own access record.
    p.svc.handle(&mut p.sh, "guest.deactivate", &[]);
    let kinds: Vec<String> = common::chain_records(&p._dirs.1.join("log2"))
        .into_iter()
        .map(|r| r.kind)
        .filter(|k| !matches!(k.as_str(), "checkpoint" | "segment" | "chain"))
        .collect();
    assert!(
        kinds.iter().all(|k| matches!(
            k.as_str(),
            "session" | "settings" | "command" | "access" | "gap"
        )),
        "{kinds:?}"
    );
}

#[test]
fn an_ordinary_window_lists_its_own_log_only() {
    let mut p = pair("rl-plain", Svc::Answers, false);
    p.action("list");
    for _ in 0..20 {
        p.step();
    }
    assert_eq!(p.wh.lists.len(), 1, "shown once");
    let (_, rows, _) = p.last_list();
    assert!(
        rows.iter()
            .all(|r| !r.id.starts_with(SERVICE_ROW) && r.id != SERVICE_STATE_ROW)
    );
    assert!(titles(rows).contains(&"make window-own"));
    assert_eq!(p.wh.next_chan, 0, "no channel opened");
}

#[test]
fn details_of_a_service_row_come_from_the_service_and_say_what_its_proof_says() {
    let mut p = pair("rl-details", Svc::Answers, true);
    p.action("list");
    p.until(settled);
    let row = p
        .last_list()
        .1
        .iter()
        .find(|r| r.title == "make service-second")
        .cloned()
        .unwrap();
    p.ui(UiEvent::Row("log".into(), row.id.clone(), "details".into()));
    assert_eq!(
        p.wh.texts.last().map(|(_, t)| t.as_str()),
        Some("Loading this record from the background session service\u{2026}")
    );
    p.until(|h| {
        h.texts
            .last()
            .is_some_and(|(_, t)| t.contains("Kept by: the background session service"))
    });
    let (panel, text) = p.wh.texts.last().unwrap().clone();
    assert_eq!(panel, "detail");
    assert!(text.contains("Command: make service-second"), "{text}");
    assert!(text.contains("Exit status: 2, failed"), "{text}");
    assert!(text.contains("Checked: "), "{text}");
    assert!(text.contains("Place in its log: log2, file "), "{text}");
    assert!(!text.contains("Log folder:"), "{text}");
    // The line about the service is not a record.
    let n = p.wh.texts.len();
    p.ui(UiEvent::Row(
        "log".into(),
        SERVICE_STATE_ROW.into(),
        "details".into(),
    ));
    assert_eq!(p.wh.texts.len(), n);
}

#[test]
fn verify_shows_the_service_check_after_the_windows_own() {
    let mut p = pair("rl-verify", Svc::Answers, true);
    p.action("list");
    p.until(settled);
    p.ui(UiEvent::Button("log".into(), "verify".into()));
    let (_, first) = p.wh.texts.last().unwrap().clone();
    assert!(first.contains("The background session service's log\nChecking\u{2026}"));
    p.until(|h| {
        h.texts.last().is_some_and(|(_, t)| {
            t.contains("The background session service's log\n") && !t.contains("Checking\u{2026}")
        })
    });
    let (panel, text) = p.wh.texts.last().unwrap().clone();
    assert_eq!(panel, "verify");
    let own = text.find("The log is intact").expect("the window's check");
    let svc = text
        .find("The background session service's log\nThe log is intact")
        .expect("the service's check");
    assert!(own < svc, "{text}");
    // The public key and the technical report stay after both.
    let key = text.find("This installation's public key").unwrap();
    assert!(svc < key, "{text}");
}

#[test]
fn an_export_from_a_session_window_holds_the_service_records_after_its_own() {
    let mut p = pair("rl-export", Svc::Answers, true);
    p.action("list");
    p.ui(UiEvent::Button("log".into(), "export".into()));
    p.ui(UiEvent::FileChosen(77, 3));
    p.until(|h| !h.written.is_empty());
    assert_eq!(p.wh.written.len(), 1);
    let note = p.wh.notes.last().unwrap();
    assert!(note.starts_with("Exported the whole log."), "{note}");
    assert!(note.ends_with(EXPORT_SERVICE), "{note}");
    // The window's log, then the service's behind the line that marks it,
    // as the record list marks its rows.
    let file = p.wh.written[0].clone();
    let (own, parts) = crabitty_plugin_audit_log::export::split_parts(&file);
    assert!(String::from_utf8_lossy(own).contains("make window-own"));
    assert!(!String::from_utf8_lossy(own).contains("make service-"));
    assert_eq!(parts.len(), 1);
    assert!(
        parts[0].0.starts_with("session service (log2"),
        "{}",
        parts[0].0
    );
    let theirs = String::from_utf8_lossy(parts[0].1).into_owned();
    assert!(theirs.contains("make service-first"), "{theirs}");
    assert!(theirs.contains("make service-second"), "{theirs}");
    // Both parts verify, each as an export of its own chain.
    let path = std::env::temp_dir().join(format!("rl-export-{}.jsonl", std::process::id()));
    std::fs::write(&path, &file).unwrap();
    let report = crabitty_plugin_audit_log::verify::verify_path(
        &path,
        &crabitty_plugin_audit_log::verify::Options::default(),
    )
    .unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(report.chains.len(), 2, "{report:?}");
    assert!(report.ok(), "{report:?}");
    // With output: the service's stored output stays with the service.
    p.ui(UiEvent::Button("log".into(), "export-output".into()));
    p.ui(UiEvent::FileChosen(77, 4));
    p.until(|h| h.written.len() == 2);
    let note = p.wh.notes.last().unwrap();
    assert!(note.ends_with(EXPORT_NO_SERVICE_OUTPUT), "{note}");
    assert!(note.contains(EXPORT_SERVICE), "{note}");
}

#[test]
fn an_export_says_when_the_service_records_cannot_be_read() {
    for (tag, mode, why) in [
        ("rl-export-older", Svc::Older, EXPORT_SERVICE_TOO_OLD),
        (
            "rl-export-down",
            Svc::NotRunning,
            "The background session service is not running.",
        ),
    ] {
        let mut p = pair(tag, mode, true);
        p.action("list");
        p.ui(UiEvent::Button("log".into(), "export".into()));
        p.ui(UiEvent::FileChosen(77, 3));
        p.until(|h| !h.written.is_empty());
        let note = p.wh.notes.last().unwrap();
        assert!(
            note.ends_with(&format!("{EXPORT_NOT_SERVICE} {why}")),
            "{note}"
        );
        let file = p.wh.written[0].clone();
        assert!(
            crabitty_plugin_audit_log::export::split_parts(&file)
                .1
                .is_empty()
        );
    }
}

#[test]
fn a_service_that_does_not_run_leaves_the_own_rows_and_says_why() {
    let mut p = pair("rl-down", Svc::NotRunning, true);
    p.action("list");
    let (_, rows, buttons) = p.last_list().clone();
    assert_eq!(rows[0].id, SERVICE_STATE_ROW);
    assert_eq!(rows[0].title, SERVICE_NOT_SHOWN);
    assert_eq!(
        rows[0].detail.as_deref(),
        Some("The background session service is not running.")
    );
    assert_eq!(rows[0].tone, Tone::Warning);
    assert!(titles(&rows).contains(&"make window-own"));
    // The window's rows page as before (none older here).
    assert!(!buttons.contains(&"older".to_owned()));
}

#[test]
fn an_older_service_is_named_as_older_and_sends_the_person_to_the_history_tab() {
    let mut p = pair("rl-older", Svc::Older, true);
    p.action("list");
    p.until(settled);
    let (_, rows, _) = p.last_list().clone();
    assert_eq!(rows[0].title, SERVICE_NOT_SHOWN);
    assert_eq!(rows[0].detail.as_deref(), Some(SERVICE_TOO_OLD));
    assert!(titles(&rows).contains(&"make window-own"));
}

#[test]
fn a_service_that_does_not_answer_is_given_up_and_a_closed_list_stays_closed() {
    let mut p = pair_waiting("rl-silent", Svc::Silent, true, Duration::from_millis(300));
    p.action("list");
    assert_eq!(p.last_list().1[0].title, SERVICE_LOADING);
    p.until(settled);
    let (_, rows, _) = p.last_list().clone();
    assert_eq!(rows[0].title, SERVICE_NOT_SHOWN);
    assert_eq!(rows[0].detail.as_deref(), Some(SERVICE_NO_ANSWER));
    // Open again, and close it while it loads: it is not shown again.
    p.action("list");
    let n = p.wh.lists.len();
    p.ui(UiEvent::PanelClosed("log".into()));
    let end = Instant::now() + Duration::from_millis(800);
    while Instant::now() < end {
        p.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(p.wh.lists.len(), n, "a closed list was shown again");
}

#[test]
fn a_pane_seen_before_its_window_was_linked_still_makes_a_session_window() {
    let mut p = pair("rl-late", Svc::Answers, false);
    // The session pane's first event came before the window was linked to
    // its session: the host said it was no session pane then.
    p.wh.unlinked = true;
    let opened = [Event::PaneOpened(wit::PaneInfo {
        id: SESSION_PANE,
        ..Default::default()
    })];
    p.win
        .handle(&mut p.wh, "guest.on-events", &wit::encode_batch(&opened));
    p.wh.unlinked = false;
    p.action("list");
    p.until(settled);
    let (_, rows, _) = p.last_list().clone();
    assert!(
        rows.iter()
            .any(|r| r.title == "make service-first" && r.id.starts_with(SERVICE_ROW)),
        "{rows:?}"
    );
}
