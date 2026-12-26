//! Command records through the daemon: scripted panes print marks, a
//! connection asks for the records and a tail hears the quiet events.
//! In-process connections; a private root per test.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crabitty_notify::{Event, EventKind, EventLimits};
use crabitty_session_proto::command::{CommandRec, CommandRows, CommandState, MarkLevel, Refusal};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, Role, SessionTarget};
use crabitty_vt_core::grid::{PromptKind, RowId};

use crate::testing::{
    TestConn, TestDaemon, TestOptions, abs, attach_params, eventually, folder_report, private_root,
};

const A: &str = "\x1b]133;A\x07";
const B: &str = "\x1b]133;B\x07";
const C: &str = "\x1b]133;C\x07";
const D0: &str = "\x1b]133;D;0\x07";
const D1: &str = "\x1b]133;D;1\x07";

fn daemon() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        ..TestOptions::default()
    })
    .unwrap()
}

/// A new attached session: its id and first pane.
fn session(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let ControlMsg::Attached { session, panes, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    (session, panes[0].pane)
}

/// A connection that hears the events matching `filter`.
fn tail(td: &TestDaemon, filter: &[&str]) -> TestConn {
    let t = td.connect();
    t.send(ControlMsg::EventsSubscribe {
        filter: filter.iter().map(|s| (*s).to_owned()).collect(),
    });
    t.expect("Done", |m| matches!(m, ControlMsg::Done));
    t
}

/// The next quiet event a tail hears.
fn heard(t: &TestConn) -> Event {
    let ControlMsg::EventNotice { json } = t.expect(
        "a quiet event",
        |m| matches!(m, ControlMsg::EventNotice { json } if json.contains("\"shell.")),
    ) else {
        unreachable!()
    };
    Event::from_json(&json, &EventLimits::default()).expect("valid event JSON")
}

/// Every event a tail got until nothing came for a while.
fn all_heard(t: &TestConn) -> Vec<String> {
    t.drain(Duration::from_millis(300))
        .into_iter()
        .filter_map(|e| match e {
            crate::testing::TestEvent::Msg(crabitty_session_proto::Message::Control(
                ControlMsg::EventNotice { json },
            )) => Some(json),
            _ => None,
        })
        .collect()
}

#[derive(Debug)]
struct Reply {
    instance: Instance,
    marks: MarkLevel,
    at_prompt: bool,
    running: Option<u64>,
    oldest: u64,
    newest: u64,
    records: Vec<CommandRec>,
}

/// One `CommandsRequest` and its answer.
fn ask_with(c: &TestConn, pane: PaneId, after: u64, max: u16) -> Result<Reply, (Refusal, String)> {
    static CALL: AtomicU32 = AtomicU32::new(1);
    let call = CALL.fetch_add(1, Ordering::Relaxed);
    c.send(ControlMsg::CommandsRequest {
        call,
        pane,
        after,
        max,
    });
    let m = c.expect("the answer to the call", |m| {
        matches!(m, ControlMsg::CommandsReply { call: n, .. } | ControlMsg::CallError { call: n, .. } if *n == call)
    });
    match m {
        ControlMsg::CommandsReply {
            pane: of,
            instance,
            marks,
            at_prompt,
            running,
            oldest,
            newest,
            records,
            ..
        } => {
            assert_eq!(of, pane);
            Ok(Reply {
                instance,
                marks,
                at_prompt,
                running,
                oldest,
                newest,
                records,
            })
        }
        ControlMsg::CallError { name, message, .. } => Err((name, message)),
        _ => unreachable!(),
    }
}

fn ask(c: &TestConn, pane: PaneId) -> Reply {
    ask_with(c, pane, 0, 128).expect("a reply")
}

/// Asks until `f` holds, well under the rate of the call.
fn ask_until(c: &TestConn, pane: PaneId, what: &str, f: impl Fn(&Reply) -> bool) -> Reply {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let r = ask(c, pane);
        if f(&r) {
            return r;
        }
        assert!(Instant::now() < until, "not in time: {what}; last {r:?}");
        std::thread::sleep(Duration::from_millis(80));
    }
}

/// The text of the rows `first..end` of the pane's primary screen.
fn rows_text(td: &TestDaemon, p: PaneId, first: u64, end: u64) -> Vec<String> {
    let h = td.handle().panes().get(p).unwrap();
    let pane = h.pane();
    let t = pane.lock();
    (first..end)
        .map(|r| {
            t.primary_grid()
                .row_by_id(RowId(r))
                .map(|row| row.text().trim_end().to_owned())
                .unwrap_or_default()
        })
        .collect()
}

/// Waits until the pane's screen shows `needle`.
fn shown(td: &TestDaemon, p: PaneId, needle: &str) {
    eventually("the output on the screen", || {
        td.handle().panes().get(p).is_some_and(|h| {
            let pane = h.pane();
            let t = pane.lock();
            (0..t.size().rows).any(|r| {
                t.grid()
                    .active_row(r)
                    .is_some_and(|row| row.text().contains(needle))
            })
        })
    });
}

fn out(td: &TestDaemon, p: PaneId, text: &str) {
    td.scripts().output(p, text.as_bytes());
}

#[test]
fn true_and_false_have_records_and_the_three_events() {
    let td = daemon();
    let t = tail(&td, &["shell.*"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");

    out(&td, p, &format!("{A}$ {B}true\r\n{C}"));
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellPrompt);
    assert!(e.data["after"].is_null());
    assert_eq!(e.pane.as_ref().unwrap().id, p.0);
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellCommandStarted);
    let first = e.data["record"].as_u64().unwrap();
    assert_eq!(e.data["command"], "true");
    // While it runs: one record, and it is the running one.
    let r = ask(&c, p);
    assert_eq!(r.running, Some(first));
    assert_eq!((r.oldest, r.newest), (first, first));
    assert_eq!(r.marks, MarkLevel::Full);
    assert!(!r.at_prompt);
    assert_eq!(r.records[0].state, CommandState::Running);
    assert_eq!(r.records[0].ended_ms, None);

    out(&td, p, D0);
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellCommandEnded);
    assert_eq!(e.data["record"], first);
    assert_eq!(e.data["end"], "finished");
    assert_eq!(e.data["exit_code"], 0);
    assert_eq!(e.data["alt_screen"], false);
    assert_eq!(e.data["command"], "true");

    out(&td, p, &format!("{A}$ {B}false\r\n{C}{D1}"));
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellPrompt);
    assert_eq!(e.data["after"], first);
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellCommandStarted);
    let second = e.data["record"].as_u64().unwrap();
    assert!(second > first, "a later record has a larger id");
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellCommandEnded);
    assert_eq!(e.data["record"], second);
    assert_eq!(e.data["exit_code"], 1);

    let r = ask(&c, p);
    assert_eq!(r.running, None);
    assert_eq!((r.oldest, r.newest), (first, second));
    assert_eq!(r.records.len(), 2);
    let (a, b) = (&r.records[0], &r.records[1]);
    assert_eq!((a.id, b.id), (first, second));
    assert_eq!((a.instance, b.instance), (r.instance, r.instance));
    assert_eq!(a.state, CommandState::Finished);
    assert_eq!(b.state, CommandState::Finished);
    assert_eq!((a.exit_code, b.exit_code), (Some(0), Some(1)));
    assert_eq!(a.command.as_deref(), Some("true"));
    assert_eq!(b.command.as_deref(), Some("false"));
    assert!(a.ended_ms.is_some_and(|e| e >= a.started_ms));
    assert!(a.duration_ms.is_some() && b.duration_ms.is_some());
    assert!(!a.alt_screen && !b.alt_screen);
    assert!(matches!(a.rows, CommandRows::Known { clipped: false, .. }));
    // Only the records after an id, and at most as many as asked.
    let after = ask_with(&c, p, first, 128).unwrap();
    assert_eq!(after.records.len(), 1);
    assert_eq!(after.records[0].id, second);
    let one = ask_with(&c, p, 0, 1).unwrap();
    assert_eq!(one.records.len(), 1);
    assert_eq!(one.records[0].id, first);
    assert_eq!((one.oldest, one.newest), (first, second));
}

#[test]
fn a_command_with_output_knows_its_rows() {
    let td = daemon();
    let t = tail(&td, &["shell.command_ended"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    out(
        &td,
        p,
        &format!("{A}$ {B}seq 3\r\n{C}one\r\ntwo\r\nthree\r\n{D0}{A}$ {B}"),
    );
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellCommandEnded);
    let r = ask(&c, p);
    assert_eq!(r.records.len(), 1);
    assert!(r.at_prompt, "a prompt came after the end");
    let CommandRows::Known {
        first,
        end,
        clipped,
        ..
    } = r.records[0].rows
    else {
        panic!("{:?}", r.records[0].rows)
    };
    assert!(!clipped);
    assert_eq!(rows_text(&td, p, first, end), ["one", "two", "three"]);
    assert_eq!(r.records[0].command.as_deref(), Some("seq 3"));
}

#[test]
fn an_interrupted_command_is_closed_by_the_next_prompt() {
    let td = daemon();
    let t = tail(&td, &["shell.*"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    out(&td, p, &format!("{A}$ {B}sleep 99\r\n{C}"));
    assert_eq!(heard(&t).kind, EventKind::ShellPrompt);
    let id = heard(&t).data["record"].as_u64().unwrap();
    // The shell lost its end mark: the next prompt closes the record.
    out(&td, p, &format!("^C\r\n{A}$ {B}"));
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellCommandEnded);
    assert_eq!(e.data["record"], id);
    assert_eq!(e.data["end"], "superseded");
    assert!(e.data["exit_code"].is_null());
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellPrompt);
    assert_eq!(e.data["after"], id);
    let r = ask(&c, p);
    assert_eq!(r.records.len(), 1);
    assert_eq!(r.records[0].state, CommandState::Superseded);
    assert_eq!(r.records[0].exit_code, None);
    assert!(r.records[0].ended_ms.is_some());
    assert_eq!(r.running, None);
    assert!(r.at_prompt);
    // A prompt drawn again raises nothing, and an end with no start is
    // ignored.
    out(&td, p, &format!("\r{A}$ {B}{D0}\r\n{A}$ {B}again"));
    shown(&td, p, "again");
    assert!(all_heard(&t).is_empty());
    let r = ask(&c, p);
    assert_eq!(r.records.len(), 1);
    assert!(r.at_prompt);
}

#[test]
fn a_pane_with_no_marks_has_no_level_and_no_records() {
    let td = daemon();
    let t = tail(&td, &["shell.*"]);
    let c = td.connect();
    let (_, p) = session(&c, "plain");
    out(&td, p, "$ make\r\nall done\r\n$ ");
    shown(&td, p, "all done");
    let r = ask(&c, p);
    assert_eq!(r.marks, MarkLevel::None);
    assert!(r.records.is_empty());
    assert_eq!((r.oldest, r.newest, r.running), (0, 0, None));
    assert!(!r.at_prompt);
    assert!(all_heard(&t).is_empty());
    // Prompt marks alone (a shell that never reports a start): a level,
    // the prompt event, and still no record.
    out(&td, p, &format!("\r{A}$ {B}"));
    assert_eq!(heard(&t).kind, EventKind::ShellPrompt);
    let r = ask(&c, p);
    assert_eq!(r.marks, MarkLevel::Prompt);
    assert!(r.at_prompt);
    assert!(r.records.is_empty());
}

/// Records are what the pane's output claimed. A program that prints the
/// marks (here `cat` of a file that holds them) gets the same records as
/// the shell, and nothing in a record tells the two apart. Nobody may take
/// a record for a fact.
#[test]
fn marks_printed_by_a_program_make_records_like_any_other() {
    let td = daemon();
    let t = tail(&td, &["shell.command_ended"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    // The shell runs `cat notes`.
    out(&td, p, &format!("{A}$ {B}cat notes\r\n{C}"));
    // The file: an end for the command that prints it, then a whole
    // command of its own with a made-up line and exit code.
    out(
        &td,
        p,
        &format!("{D0}{A}$ {B}deploy --production\r\n{C}released\r\n\x1b]133;D;7\x07"),
    );
    // The shell's own end for `cat`: no command runs by now.
    out(&td, p, &format!("{D0}{A}$ {B}"));
    assert_eq!(heard(&t).data["exit_code"], 0);
    assert_eq!(heard(&t).data["exit_code"], 7);
    let r = ask_until(&c, p, "the prompt after the file", |r| r.at_prompt);
    assert_eq!(r.records.len(), 2);
    let (real, forged) = (&r.records[0], &r.records[1]);
    assert_eq!(real.command.as_deref(), Some("cat notes"));
    assert_eq!(forged.command.as_deref(), Some("deploy --production"));
    assert_eq!(forged.exit_code, Some(7));
    // The same shape in every field that could tell them apart.
    assert_eq!(forged.state, real.state);
    assert_eq!(forged.instance, real.instance);
    assert_eq!(forged.cwd, real.cwd);
    assert_eq!(forged.alt_screen, real.alt_screen);
    assert!(matches!(forged.rows, CommandRows::Known { .. }));
    assert!(matches!(real.rows, CommandRows::Known { .. }));
    assert!(forged.id > real.id);
}

#[test]
fn a_folder_reported_for_another_machine_leaves_a_record_without_one() {
    let td = daemon();
    let t = tail(&td, &["shell.command_ended"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    let run = |name: &str| {
        out(&td, p, &format!("{A}$ {B}{name}\r\n{C}{D0}"));
        let _ = heard(&t);
    };
    out(&td, p, &folder_report("/srv/app"));
    run("here");
    // Under `ssh`: the folder is one of the other machine.
    out(&td, p, "\x1b]7;file://far.example/home/guest\x07");
    run("there");
    // Back: a report with no host.
    out(&td, p, &folder_report("/srv/app/src"));
    run("back");
    let r = ask(&c, p);
    let cwd: Vec<Option<&str>> = r.records.iter().map(|x| x.cwd.as_deref()).collect();
    let (app, src) = (abs("/srv/app"), abs("/srv/app/src"));
    assert_eq!(cwd, [Some(app.as_str()), None, Some(src.as_str())]);
}

#[test]
fn a_pane_that_ends_closes_its_running_record() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: "shell.on_exit = \"hold\"\n".into(),
        ..TestOptions::default()
    })
    .unwrap();
    let t = tail(&td, &["shell.*"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    out(&td, p, &format!("{A}$ {B}exec vim\r\n{C}\x1b[?1049h"));
    assert_eq!(heard(&t).kind, EventKind::ShellPrompt);
    let id = heard(&t).data["record"].as_u64().unwrap();
    td.scripts().exit(p, 3);
    let e = heard(&t);
    assert_eq!(e.kind, EventKind::ShellCommandEnded);
    assert_eq!(e.data["record"], id);
    assert_eq!(e.data["end"], "pane_exited");
    assert!(e.data["exit_code"].is_null());
    assert_eq!(e.data["alt_screen"], true);
    let r = ask(&c, p);
    assert_eq!(r.records.len(), 1);
    assert_eq!(r.records[0].state, CommandState::PaneExited);
    assert!(r.records[0].alt_screen);
    assert_eq!(r.running, None);
    assert!(!r.at_prompt);
}

#[test]
fn a_respawned_pane_starts_with_no_records() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: "shell.on_exit = \"hold\"\n".into(),
        ..TestOptions::default()
    })
    .unwrap();
    let t = tail(&td, &["shell.command_ended"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    out(
        &td,
        p,
        &format!("{A}$ {B}true\r\n{C}{D0}{A}$ {B}exit\r\n{C}"),
    );
    let _ = heard(&t);
    td.scripts().exit(p, 0);
    // The record of `exit` is closed by the end of the program.
    assert_eq!(heard(&t).data["end"], "pane_exited");
    let before = ask(&c, p);
    assert_eq!(before.records.len(), 2);
    assert_eq!(before.marks, MarkLevel::Full);
    c.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::RespawnPane { pane: p },
    });
    let after = ask_until(&c, p, "the new instance", |r| r.instance != before.instance);
    assert!(after.records.is_empty());
    assert_eq!(after.marks, MarkLevel::None);
    assert_eq!((after.oldest, after.newest), (0, 0));
}

#[test]
fn the_call_is_refused_by_name() {
    let td = daemon();
    let c = td.connect();
    let (_, p) = session(&c, "mine");
    // `max` is 1 to 128.
    for max in [0, 129, u16::MAX] {
        let (name, message) = ask_with(&c, p, 0, max).unwrap_err();
        assert_eq!(name, Refusal::Invalid);
        assert_eq!(message, "max is 1 to 128");
    }
    // A pane that does not exist.
    let (name, message) = ask_with(&c, PaneId(u64::MAX - 7), 0, 1).unwrap_err();
    assert_eq!(name, Refusal::NotFound);
    assert_eq!(message, "no such pane in this session");
    // A pane of another session answers the same: the call does not say
    // which panes exist elsewhere.
    let other = td.connect();
    let (_, q) = session(&other, "theirs");
    assert_eq!(ask_with(&c, q, 0, 1).unwrap_err().0, Refusal::NotFound);
    // A connection attached to nothing.
    let nobody = td.connect();
    assert_eq!(ask_with(&nobody, p, 0, 1).unwrap_err().0, Refusal::NotFound);
    // Its own pane still answers.
    assert!(ask_with(&c, p, 0, 1).is_ok());
}

#[test]
fn a_read_only_attachment_may_ask() {
    let td = daemon();
    let t = tail(&td, &["shell.command_ended"]);
    let c = td.connect();
    let (sid, p) = session(&c, "shared");
    out(&td, p, &format!("{A}$ {B}make\r\n{C}{D0}"));
    let _ = heard(&t);
    let ro = td.connect_as(ClientKind::Tui, features::OFFERED, Role::ReadOnly);
    ro.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    ro.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let r = ask(&ro, p);
    assert_eq!(r.records.len(), 1);
    assert_eq!(r.records[0].command.as_deref(), Some("make"));
}

#[test]
fn a_peer_without_the_feature_sees_no_new_kind_and_no_new_event() {
    let td = daemon();
    let c = td.connect();
    let (sid, p) = session(&c, "work");
    let old = td.connect_as(
        ClientKind::Tui,
        features::OFFERED & !features::COMMANDS,
        Role::ReadWrite,
    );
    old.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    old.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    // It names the quiet types in a tail and still hears none of them.
    old.send(ControlMsg::EventsSubscribe {
        filter: vec!["shell.*".into(), "shell.prompt".into()],
    });
    old.expect("Done", |m| matches!(m, ControlMsg::Done));
    let new = tail(&td, &["shell.command_ended"]);
    out(&td, p, &format!("{A}$ {B}make\r\n{C}{D0}"));
    let _ = heard(&new);
    // The call is not part of what it negotiated: refused as any kind it
    // did not negotiate, and never answered with a kind it does not know.
    old.send(ControlMsg::CommandsRequest {
        call: 9,
        pane: p,
        after: 0,
        max: 1,
    });
    let got = old.drain(Duration::from_millis(400));
    for e in &got {
        if let crate::testing::TestEvent::Msg(crabitty_session_proto::Message::Control(m)) = e {
            assert!(
                !matches!(
                    m,
                    ControlMsg::CommandsReply { .. } | ControlMsg::CallError { .. }
                ),
                "{m:?}"
            );
            assert!(
                !matches!(m, ControlMsg::EventNotice { json } if json.contains("\"shell.")),
                "{m:?}"
            );
        }
    }
    assert!(
        got.iter().any(|e| matches!(
            e,
            crate::testing::TestEvent::Msg(crabitty_session_proto::Message::Control(
                ControlMsg::Error {
                    code: ErrorCode::Unsupported,
                    ..
                }
            ))
        )),
        "{got:?}"
    );
}

#[test]
fn a_tail_hears_quiet_events_only_when_it_names_them() {
    let td = daemon();
    let every = tail(&td, &[]);
    let star = tail(&td, &["*"]);
    let command = tail(&td, &["command.*"]);
    let named = tail(&td, &["shell.*"]);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    out(&td, p, &format!("{A}$ {B}make\r\n{C}{D0}"));
    assert_eq!(heard(&named).kind, EventKind::ShellPrompt);
    assert_eq!(heard(&named).kind, EventKind::ShellCommandStarted);
    assert_eq!(heard(&named).kind, EventKind::ShellCommandEnded);
    for (name, t) in [("no filter", &every), ("*", &star), ("command.*", &command)] {
        let got = all_heard(t);
        assert!(
            got.iter().all(|j| !j.contains("\"shell.")),
            "{name}: {got:?}"
        );
    }
}

#[test]
fn a_finished_command_reaches_the_command_log_as_a_window_fills_it() {
    use crabitty_core::events::CommandEvent;
    let td = daemon();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    // What the plugin host does for a plugin that holds
    // `terminal.commands`.
    log.attach();
    let t = tail(&td, &["shell.command_ended"]);
    let c = td.connect();
    let (sid, p) = session(&c, "work");
    out(&td, p, &folder_report("/srv/app"));
    out(&td, p, &format!("{A}$ {B}make test\r\n{C}ok\r\n{D1}"));
    let _ = heard(&t);
    // Closed by the next prompt, not by an end mark: no entry.
    out(&td, p, &format!("{A}$ {B}sleep 9\r\n{C}"));
    out(&td, p, &format!("^C\r\n{A}$ {B}"));
    let _ = heard(&t);
    // An end mark with no start: no record, so no entry.
    out(&td, p, &format!("{D0}{A}$ {B}"));
    let r = ask_until(&c, p, "two records", |r| r.records.len() == 2);
    assert_eq!(r.records[1].state, CommandState::Superseded);
    let got = log.drain();
    assert_eq!(got.len(), 1, "{got:?}");
    let CommandEvent::Finished(rec) = &got[0] else {
        panic!("{got:?}")
    };
    assert_eq!(rec.window, crabitty_core::layout::WindowId(sid.0));
    assert_eq!(rec.pane, crabitty_core::layout::PaneId(p.0));
    assert_eq!(rec.exit_code, Some(1));
    assert_eq!(rec.command.as_deref(), Some("make test"));
    assert_eq!(rec.cwd.as_deref(), Some(abs("/srv/app").as_str()));
    let (input, output) = (rec.input_started.unwrap(), rec.output_started.unwrap());
    assert!(input <= output && output <= rec.finished);
    assert_eq!(rec.duration, Some(rec.finished - output));
}

#[test]
fn a_restart_leaves_no_records_and_the_marks_in_the_scrollback() {
    let root = private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.persist_scrollback = true\nsessiond.resurrect = \"ask\"\n".into(),
        root: Some(root.clone()),
        ..TestOptions::default()
    };
    let (sid, p) = {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        let t = tail(&td, &["shell.command_ended"]);
        let c = td.connect();
        let (sid, p) = session(&c, "keep");
        out(
            &td,
            p,
            &format!("{A}$ {B}make\r\n{C}built it\r\n{D0}{A}$ {B}"),
        );
        let _ = heard(&t);
        let r = ask_until(&c, p, "the prompt", |r| r.at_prompt);
        assert_eq!(r.records.len(), 1);
        td.stop();
        (sid, p)
    };
    // The marks are in what was saved.
    let marks: Vec<PromptKind> = {
        let store = crate::persist::Store::open(&root.join("state")).unwrap();
        let saved = store
            .load_scrollback(sid, p)
            .unwrap()
            .expect("a saved pane");
        let t =
            crabitty_vt_core::Terminal::restore_state(&saved.snapshot.state, Default::default())
                .unwrap();
        let g = t.primary_grid();
        (g.oldest_row_id().0..=g.active_row_id(t.size().rows - 1).0)
            .filter_map(|r| g.row_by_id(RowId(r)))
            .flat_map(|row| {
                row.row()
                    .prompt_marks()
                    .iter()
                    .map(|m| m.kind)
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    for kind in [
        PromptKind::PromptStart,
        PromptKind::CommandStart,
        PromptKind::OutputStart,
        PromptKind::CommandEnd,
    ] {
        assert!(marks.contains(&kind), "{kind:?} in {marks:?}");
    }
    let td = TestDaemon::start_with(opts).unwrap();
    let t = tail(&td, &["shell.*"]);
    let c = td.connect();
    c.send(ControlMsg::Resurrect {
        target: SessionTarget::Name("keep".into()),
    });
    c.expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    c.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    // The saved rows are shown again above the new shell.
    shown(&td, p, "built it");
    // And made no record, no level and no event: a new shell runs there.
    let r = ask(&c, p);
    assert!(r.records.is_empty(), "{r:?}");
    assert_eq!(r.marks, MarkLevel::None);
    assert!(!r.at_prompt);
    assert_eq!((r.oldest, r.newest), (0, 0));
    assert!(all_heard(&t).is_empty());
    // The new shell's commands get records, with ids above every id of
    // the session that was saved.
    out(&td, p, &format!("{A}$ {B}true\r\n{C}{D0}"));
    let r = ask_until(&c, p, "a record", |r| r.records.len() == 1);
    assert!(r.records[0].id > p.0 && r.records[0].id > sid.0);
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_old_mark_seeds_the_jobs_state() {
    use crabitty_core::jobs::PaneJobs;
    let seed = |kind| crate::commands::rows::Seed {
        kind,
        row: RowId(41),
        col: 2,
    };
    let mut j = PaneJobs::default();
    super::seed_jobs(&mut j, seed(PromptKind::PromptStart));
    assert!(j.at_prompt);
    assert_eq!(j.input_at, None);
    let mut j = PaneJobs::default();
    super::seed_jobs(&mut j, seed(PromptKind::CommandStart));
    assert!(j.at_prompt);
    assert_eq!(j.input_at, Some((41, 2)));
    for kind in [PromptKind::OutputStart, PromptKind::CommandEnd] {
        let mut j = PaneJobs {
            at_prompt: true,
            input_at: Some((1, 1)),
            ..PaneJobs::default()
        };
        super::seed_jobs(&mut j, seed(kind));
        assert!(!j.at_prompt);
        assert_eq!(j.input_at, None);
        // No command is made up from an old mark.
        assert!(!j.command_ran);
    }
}

/// The capture events the daemon's command log holds, once at least `n`
/// are there.
fn capture_until(
    log: &crabitty_core::events::CommandLog,
    n: usize,
) -> Vec<crabitty_core::plugins::CaptureEvent> {
    let got = std::cell::RefCell::new(Vec::new());
    eventually("capture events", || {
        got.borrow_mut().extend(log.drain_capture().events);
        got.borrow().len() >= n
    });
    got.into_inner()
}

fn begins_ends(
    got: &[crabitty_core::plugins::CaptureEvent],
) -> (
    Vec<crabitty_core::plugins::CommandStart>,
    Vec<crabitty_core::events::CommandRecord>,
) {
    use crabitty_core::plugins::CaptureEvent as Cap;
    let mut b = Vec::new();
    let mut e = Vec::new();
    for x in got {
        match x {
            Cap::Begin(s) => b.push((**s).clone()),
            Cap::End(r) => e.push((**r).clone()),
            _ => {}
        }
    }
    (b, e)
}

#[test]
fn daemon_record_has_session_name_and_typed_by() {
    use crabitty_core::events::{CommandEvent, EndState};
    let td = daemon();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    log.attach();
    let c = td.connect();
    let (sid, p) = session(&c, "build-box");
    // Another account the owner shares the session with attaches too.
    let g = td.connect_guest(ClientKind::Test, Role::ReadWrite, &["build-box"]);
    g.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    g.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    // Both type before the command starts: the owner first.
    eventually("the owner's route", || c.type_in(p, b"m"));
    eventually("the guest's route", || g.type_in(p, b"ake"));
    assert!(c.type_in(p, b"\r"), "once each");
    out(&td, p, "\x1b]7;file://web1/srv/app\x07");
    out(&td, p, &format!("{A}$ {B}make\r\n{C}ok\r\n{D0}"));
    let got = capture_until(&log, 2);
    let (b, e) = begins_ends(&got);
    assert_eq!(b.len(), 1, "{got:?}");
    let f = &b[0].facts;
    assert_eq!(f.session, Some(sid.0));
    assert_eq!(f.session_name.as_deref(), Some("build-box"));
    assert_eq!(f.host.as_deref(), Some("web1"));
    assert_eq!(f.cmd, 1);
    assert!(f.capture > 0);
    assert_eq!(f.user, crabitty_core::elevation::local_account());
    assert_eq!(f.window_title, None, "a session is no window");
    assert_eq!(b[0].command_line.as_deref(), Some("make"));
    assert_eq!(b[0].window, crabitty_core::layout::WindowId(sid.0));
    assert_eq!(e.len(), 1, "{got:?}");
    assert_eq!(e[0].facts.capture, f.capture);
    assert_eq!(e[0].outcome.state, EndState::Finished);
    assert_eq!(e[0].outcome.typed_by, ["local", "shared:guest"]);
    assert_eq!(e[0].exit_code, Some(0));
    // The 1.0 log has the same record, facts and all.
    let old = log.drain();
    let Some(CommandEvent::Finished(r)) = old.last() else {
        panic!("{old:?}")
    };
    assert_eq!(r.outcome.typed_by, e[0].outcome.typed_by);
    assert_eq!(r.facts.session_name.as_deref(), Some("build-box"));
    // Nobody typed before the next one.
    out(&td, p, &format!("{A}$ {B}ls\r\n{C}{D0}"));
    let got = capture_until(&log, 2);
    let (b, e) = begins_ends(&got);
    assert_eq!(b[0].facts.cmd, 2);
    assert!(e[0].outcome.typed_by.is_empty(), "{:?}", e[0].outcome);
}

/// What a client types while a command runs may be that command's input
/// or the next command's line: it is named in both records, never in none.
#[test]
fn typing_while_a_command_runs_is_named_in_both_records() {
    let td = daemon();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    log.attach();
    let c = td.connect();
    let (sid, p) = session(&c, "build-box");
    let g = td.connect_guest(ClientKind::Test, Role::ReadWrite, &["build-box"]);
    g.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    g.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    eventually("the owner's route", || c.type_in(p, b"sleep 9\r"));
    out(&td, p, &format!("{A}$ {B}sleep 9\r\n{C}"));
    let got = capture_until(&log, 1);
    assert_eq!(begins_ends(&got).0.len(), 1, "{got:?}");
    // The other account types its command ahead, while `sleep` runs.
    eventually("the guest's route", || g.type_in(p, b"rm -r build\r"));
    out(&td, p, D0);
    out(&td, p, &format!("{A}$ {B}rm -r build\r\n{C}{D0}"));
    let got = capture_until(&log, 3);
    let (b, e) = begins_ends(&got);
    assert_eq!(b.len(), 1, "{got:?}");
    assert_eq!(e.len(), 2, "{got:?}");
    assert_eq!(e[0].command.as_deref(), Some("sleep 9"));
    assert_eq!(e[0].outcome.typed_by, ["local", "shared:guest"]);
    assert_eq!(e[1].command.as_deref(), Some("rm -r build"));
    assert_eq!(e[1].outcome.typed_by, ["shared:guest"]);
    // Nobody typed since: the next one names nobody.
    out(&td, p, &format!("{A}$ {B}ls\r\n{C}{D0}"));
    let got = capture_until(&log, 2);
    let (_, e) = begins_ends(&got);
    assert!(e[0].outcome.typed_by.is_empty(), "{:?}", e[0].outcome);
}

#[test]
fn superseded_command_is_logged() {
    use crabitty_core::events::EndState;
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: "shell.on_exit = \"hold\"\n".into(),
        ..TestOptions::default()
    })
    .unwrap();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    log.attach();
    let c = td.connect();
    let (_, p) = session(&c, "work");
    // Closed by the next prompt.
    out(&td, p, &format!("{A}$ {B}sleep 9\r\n{C}"));
    out(&td, p, &format!("^C\r\n{A}$ "));
    // Closed by the next start; B alone changes nothing.
    out(&td, p, &format!("{B}vi\r\n{C}"));
    out(&td, p, &format!("{B}top\r\n{C}"));
    let got = capture_until(&log, 5);
    let (b, e) = begins_ends(&got);
    assert_eq!(b.len(), 3, "{got:?}");
    assert_eq!(e.len(), 2, "{got:?}");
    assert!(e.iter().all(|r| r.outcome.state == EndState::Superseded));
    assert!(e.iter().all(|r| r.exit_code.is_none()));
    assert_eq!(e[0].command.as_deref(), Some("sleep 9"));
    assert_eq!(e[1].command.as_deref(), Some("vi"));
    // Not in the 1.0 log: `command-finished` is for end marks only.
    assert!(log.drain().is_empty());
    // The pane's program ends while `top` runs.
    td.scripts().exit(p, 3);
    let got = capture_until(&log, 1);
    let (_, e) = begins_ends(&got);
    assert_eq!(e.len(), 1, "{got:?}");
    assert_eq!(e[0].outcome.state, EndState::PaneExited);
    assert_eq!(e[0].facts.capture, b[2].facts.capture);
    assert_eq!(e[0].command.as_deref(), Some("top"));
}

struct NoReady;
impl crabitty_core::plugins::CaptureSink for NoReady {}

/// A daemon pane's output is captured and bound to its command, as in the
/// window (plugins spec 26.5).
#[test]
fn daemon_pane_capture_delivers_frames() {
    use crabitty_core::capture::{Budget, CaptureHub, CaptureOptions};
    use crabitty_core::plugins::{CaptureEvent as Cap, PaneAccess as _};
    let td = daemon();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    log.attach();
    let c = td.connect();
    let (_, p) = session(&c, "cap");
    let view = td.ports().panes_view.clone().expect("the daemon's panes");
    let hub = CaptureHub::new(
        CaptureOptions {
            head_bytes: 64 * 1024,
            tail_bytes: 4096,
            keep_fullscreen: false,
            unmarked: false,
        },
        std::sync::Arc::new(NoReady),
    );
    let pc = view
        .capture_output(crabitty_core::layout::PaneId(p.0), Some(&hub))
        .expect("a daemon pane is captured");
    out(
        &td,
        p,
        &format!("{A}$ {B}make\r\n{C}built\r\nok\r\n{D0}{A}$ "),
    );
    let got = capture_until(&log, 2);
    let (b, e) = begins_ends(&got);
    let id = b[0].facts.capture;
    assert_eq!(e[0].facts.capture, id);
    let data = std::cell::RefCell::new(Vec::new());
    let finished = std::cell::RefCell::new(Vec::new());
    eventually("the command's output", || {
        let mut budget = Budget {
            bytes: usize::MAX,
            events: 1000,
        };
        let t = pc.take(&mut budget, &|_| true, &mut || 1);
        for ev in t.events {
            if let Cap::Data { capture, bytes, .. } = ev {
                assert_eq!(capture, id);
                data.borrow_mut().extend(bytes);
            }
        }
        finished.borrow_mut().extend(t.finished);
        !finished.borrow().is_empty()
    });
    let (data, finished) = (data.into_inner(), finished.into_inner());
    assert_eq!(data, b"built\r\nok\r\n");
    assert_eq!(finished, vec![(id, 11)]);
    assert!(
        view.capture_output(crabitty_core::layout::PaneId(9_999_999), Some(&hub))
            .is_none()
    );
}

// ------------------------------------------------ panes connected with ssh

fn connection(
    marks: crabitty_session_proto::remote::SshMarks,
) -> crabitty_session_proto::remote::RemoteSpawn {
    crabitty_session_proto::remote::RemoteSpawn {
        alias: "web".into(),
        wsl_distro: None,
        marks,
        target: Some("me@web.example:22".into()),
        jump: None,
        group: Some("Clients".into()),
        source: "dev.example.ssh".into(),
    }
}

/// Sends `IntentSsh` for a new tab and waits for its answer.
fn open_ssh(
    c: &TestConn,
    id: u64,
    remote: crabitty_session_proto::remote::RemoteSpawn,
) -> crabitty_session_proto::intent::IntentOutcome {
    c.send(ControlMsg::IntentSsh {
        id,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::NewTab(Launch {
            argv: Some(vec!["ssh".into(), "--".into(), "web".into()]),
            ..Launch::default()
        }),
        remote,
    });
    let ControlMsg::IntentResult { outcome, .. } = c.expect(
        "the intent's answer",
        |m| matches!(m, ControlMsg::IntentResult { id: i, .. } if *i == id),
    ) else {
        unreachable!()
    };
    outcome
}

/// Broken, this shows the daemon starting a pane for `IntentSsh` without
/// the connection's facts (it would run whatever the intent's argv says,
/// and its commands would carry no label), the label taken from what the
/// host printed (OSC 7 names another host here) instead of the launch, an
/// ordinary pane getting a label whatever its output says, or the facts
/// not checked again on receipt.
#[test]
fn an_ssh_intent_starts_a_connection_whose_fact_labels_its_commands() {
    use crabitty_session_proto::intent::IntentOutcome;
    use crabitty_session_proto::remote::SshMarks;
    let td = daemon();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    log.attach();
    let c = td.connect();
    let (_, first) = session(&c, "remote");
    assert!(matches!(
        open_ssh(&c, 1, connection(SshMarks::Posix)),
        IntentOutcome::Applied { .. }
    ));
    let p = *td.scripts().started().last().unwrap();
    assert_ne!(p, first);
    let r = td.scripts().request(p);
    let remote = r.remote.expect("the request carries the connection");
    assert_eq!(remote.alias, "web");
    assert_eq!(
        remote.marks,
        crabitty_core::remote_launch::RemoteMarks::Posix
    );
    assert_eq!(remote.group.as_deref(), Some("Clients"));
    // The host claims to be another host: `host` is its claim, `via` the
    // terminal's own knowledge.
    out(&td, p, "\x1b]7;file://elsewhere/srv\x07");
    out(&td, p, &format!("{A}$ {B}make\r\n{C}ok\r\n{D0}"));
    // An ordinary pane printing the same has no label.
    out(&td, first, "\x1b]7;file://web/srv\x07");
    out(&td, first, &format!("{A}$ {B}ls\r\n{C}{D0}"));
    let got = capture_until(&log, 4);
    let (b, _) = begins_ends(&got);
    let mine = b
        .iter()
        .find(|s| s.pane.0 == p.0)
        .expect("the connection's");
    assert_eq!(mine.facts.host.as_deref(), Some("elsewhere"));
    let via = mine.facts.via.as_ref().expect("the fact");
    assert_eq!(via.launch.alias, "web");
    assert_eq!(via.marks, crabitty_core::remote_launch::ViaMarks::Injected);
    let plain = b
        .iter()
        .find(|s| s.pane.0 == first.0)
        .expect("the ordinary");
    assert!(plain.facts.via.is_none(), "{:?}", plain.facts);
    assert_eq!(plain.facts.host.as_deref(), Some("web"));

    // A fact the daemon does not accept: refused, nothing started.
    let before = td.scripts().started().len();
    let mut bad = connection(SshMarks::Posix);
    bad.alias = "-oProxyCommand=sh".into();
    assert!(matches!(open_ssh(&c, 2, bad), IntentOutcome::Failed(_)));
    assert_eq!(td.scripts().started().len(), before);
}

/// Broken, this shows a connection that did not negotiate the bit (an
/// older window, a peer from another account) getting a pane whose
/// program the daemon builds, or the bit not offered by this daemon.
#[test]
fn only_a_connection_with_the_bit_gets_an_ssh_pane() {
    use crabitty_session_proto::intent::IntentOutcome;
    use crabitty_session_proto::remote::SshMarks;
    assert_ne!(features::OFFERED & features::REMOTE_MARKS, 0);
    assert_eq!(crate::conn::GUEST_FEATURES & features::REMOTE_MARKS, 0);
    let td = daemon();
    let old = td.connect_as(
        ClientKind::Gui,
        features::OFFERED & !features::REMOTE_MARKS,
        Role::ReadWrite,
    );
    session(&old, "older");
    let before = td.scripts().started().len();
    assert_eq!(
        open_ssh(&old, 1, connection(SshMarks::Posix)),
        IntentOutcome::Forbidden
    );
    assert_eq!(td.scripts().started().len(), before);
    // With the bit: the pane starts.
    let c = td.connect();
    session(&c, "newer");
    assert!(matches!(
        open_ssh(&c, 2, connection(SshMarks::Plain)),
        IntentOutcome::Applied { .. }
    ));
    let p = *td.scripts().started().last().unwrap();
    let r = td.scripts().request(p).remote.expect("the connection");
    assert_eq!(r.marks, crabitty_core::remote_launch::RemoteMarks::Plain);
}

/// Broken, this shows a host that refused the command marks closing its
/// pane (the person would never see why, nor be offered a plain
/// connection), a respawn that does not start the connection again or
/// sends the marks again, or a plain end of a connection (status 0, or
/// ssh's own 255) taken for such a refusal.
#[test]
fn a_refused_connection_holds_and_respawns_without_marks() {
    use crabitty_session_proto::intent::{Intent, IntentOutcome};
    use crabitty_session_proto::remote::SshMarks;
    let td = daemon();
    let c = td.connect();
    let (_, _) = session(&c, "refused");
    assert!(matches!(
        open_ssh(&c, 1, connection(SshMarks::Posix)),
        IntentOutcome::Applied { .. }
    ));
    let p = *td.scripts().started().last().unwrap();
    td.scripts().exit(p, 127);
    let ControlMsg::PaneMeta { meta, .. } = c.expect(
        "the held pane's banner",
        |m| matches!(m, ControlMsg::PaneMeta { meta, .. } if meta.hold_text.is_some()),
    ) else {
        unreachable!()
    };
    assert_eq!(
        meta.hold_text.as_deref(),
        Some(crabitty_core::instance::marks_refused_banner().as_str())
    );
    // "Connect without command marks": the same pane again, plain.
    c.send(ControlMsg::Intent {
        id: 9,
        rev: 0,
        intent: Intent::RespawnPane { pane: p },
    });
    c.expect("the respawn's answer", |m| {
        matches!(
            m,
            ControlMsg::IntentResult {
                id: 9,
                outcome: IntentOutcome::Applied { .. }
            }
        )
    });
    eventually("the pane started again", || {
        td.scripts()
            .request(p)
            .remote
            .is_some_and(|r| r.marks == crabitty_core::remote_launch::RemoteMarks::Plain)
    });
    let r = td.scripts().request(p).remote.unwrap();
    assert_eq!(r.alias, "web");

    // An end with status 0 at once is no refusal: the usual banner or close.
    assert!(matches!(
        open_ssh(&c, 2, connection(SshMarks::Posix)),
        IntentOutcome::Applied { .. }
    ));
    let q = *td.scripts().started().last().unwrap();
    td.scripts().exit(q, 0);
    let seen = c.drain(Duration::from_millis(400));
    let refused = crabitty_core::instance::marks_refused_banner();
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            crate::testing::TestEvent::Msg(crabitty_session_proto::Message::Control(
                ControlMsg::PaneMeta { meta, .. }
            )) if meta.hold_text.as_deref() == Some(refused.as_str())
        )),
        "{seen:?}"
    );

    // Neither is ssh failing by itself (255 at once: the host down, a
    // refused key): nothing is known about the marks.
    assert!(matches!(
        open_ssh(&c, 3, connection(SshMarks::Posix)),
        IntentOutcome::Applied { .. }
    ));
    let s = *td.scripts().started().last().unwrap();
    td.scripts()
        .exit(s, crabitty_core::instance::SSH_OWN_FAILURE);
    let seen = c.drain(Duration::from_millis(400));
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            crate::testing::TestEvent::Msg(crabitty_session_proto::Message::Control(
                ControlMsg::PaneMeta { meta, .. }
            )) if meta.hold_text.as_deref() == Some(refused.as_str())
        )),
        "{seen:?}"
    );
}

/// Broken, this shows a respawned connection sending the command marks
/// again (only a launch the plugin asks for at that moment may send them),
/// or starting without its fact.
#[test]
fn a_respawned_connection_starts_plain_with_its_fact() {
    use crabitty_session_proto::intent::{Intent, IntentOutcome};
    use crabitty_session_proto::remote::SshMarks;
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: "shell.on_exit = \"hold\"\n".into(),
        ..TestOptions::default()
    })
    .unwrap();
    let c = td.connect();
    session(&c, "again");
    assert!(matches!(
        open_ssh(&c, 1, connection(SshMarks::Posix)),
        IntentOutcome::Applied { .. }
    ));
    let p = *td.scripts().started().last().unwrap();
    // The marks worked: a prompt came, then the connection ended.
    out(&td, p, &format!("{A}$ {B}"));
    td.scripts().exit(p, 0);
    c.expect(
        "the held pane",
        |m| matches!(m, ControlMsg::PaneMeta { meta, .. } if meta.hold_text.is_some()),
    );
    c.send(ControlMsg::Intent {
        id: 9,
        rev: 0,
        intent: Intent::RespawnPane { pane: p },
    });
    c.expect("the respawn's answer", |m| {
        matches!(
            m,
            ControlMsg::IntentResult {
                id: 9,
                outcome: IntentOutcome::Applied { .. }
            }
        )
    });
    eventually("the pane started again, plain", || {
        td.scripts()
            .request(p)
            .remote
            .is_some_and(|r| r.marks == crabitty_core::remote_launch::RemoteMarks::Plain)
    });
    let r = td.scripts().request(p).remote.unwrap();
    assert_eq!(r.alias, "web");
    assert_eq!(r.target.as_deref(), Some("me@web.example:22"));
    assert_eq!(r.group.as_deref(), Some("Clients"));
}

/// Every file under `dir`, read whole.
fn files_under(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else if let Ok(bytes) = std::fs::read(&path) {
            out.push((path, bytes));
        }
    }
    out
}

/// Broken, this shows a saved session holding the command marks of a
/// connection (a 6 KiB word in its layout file), or a resurrected session
/// starting its connection again: with the marks (only a launch the plugin
/// asks for at that moment may send them), or at all (a resurrection
/// starts shells only, and says what ran before).
#[test]
fn a_resurrected_connection_is_a_shell_that_says_what_ran() {
    use crabitty_session_proto::intent::IntentOutcome;
    use crabitty_session_proto::remote::SshMarks;
    let root = private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.resurrect = \"ask\"\n".into(),
        root: Some(root.clone()),
        ..TestOptions::default()
    };
    let p = {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        let c = td.connect();
        session(&c, "far");
        assert!(matches!(
            open_ssh(&c, 1, connection(SshMarks::Posix)),
            IntentOutcome::Applied { .. }
        ));
        let p = *td.scripts().started().last().unwrap();
        out(&td, p, &format!("{A}$ {B}"));
        let state = td.state_dir();
        td.stop();
        let word = crabitty_core::remote_marks::posix_command().as_bytes();
        let saved = files_under(&state);
        assert!(!saved.is_empty());
        for (path, bytes) in &saved {
            assert!(
                !bytes.windows(word.len()).any(|w| w == word),
                "{} holds the command marks",
                path.display()
            );
        }
        p
    };
    let td = TestDaemon::start_with(opts).unwrap();
    let c = td.connect();
    c.send(ControlMsg::Resurrect {
        target: SessionTarget::Name("far".into()),
    });
    c.expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    assert!(td.scripts().started().contains(&p));
    let r = td.scripts().request(p);
    assert!(r.remote.is_none(), "{:?}", r.remote);
    assert_eq!(r.launch.argv, None);
    let h = td.handle().panes().get(p).unwrap();
    let text: Vec<String> = {
        let pane = h.pane();
        let t = pane.lock();
        (0..t.size().rows)
            .filter_map(|r| Some(t.grid().active_row(r)?.text()))
            .collect()
    };
    assert!(
        text.iter().any(|l| l.contains("was running: ssh -- web")),
        "{text:?}"
    );
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}

/// The secret the scripted pane's shell signs with (its jobs secret).
fn pane_secret(td: &TestDaemon, p: PaneId) -> String {
    let report = td.scripts().jobs_report(p).expect("a secret");
    report.split(';').nth(2).expect("jobs;<secret>;").to_owned()
}

/// Broken, this shows the fault in the daemon: a remote shell's own marks
/// ending the local `ssh` record as superseded (in the plugins' records or
/// in the pane's record ring), its command not under `ssh`, or `ssh`
/// losing its real end.
#[test]
fn a_remote_shells_marks_are_entries_under_the_ssh_command_in_the_daemon() {
    use crabitty_core::events::EndState;
    let td = daemon();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    log.attach();
    td.scripts().jobs_next_spawn();
    let c = td.connect();
    let (_, p) = session(&c, "work");
    let key = pane_secret(&td, p);
    let sg = |k: &str| format!("\x1b]133;{k};k={key}\x07");
    out(
        &td,
        p,
        &format!("{}$ {}ssh host\r\n{}banner\r\n", sg("A"), sg("B"), sg("C")),
    );
    out(&td, p, &format!("{A}h$ {B}ls\r\n{C}a b\r\n{D0}{A}h$ "));
    let got = capture_until(&log, 3);
    let (b, e) = begins_ends(&got);
    assert_eq!(b.len(), 2, "{got:?}");
    assert_eq!(b[0].command_line.as_deref(), Some("ssh host"));
    assert_eq!(b[0].facts.parent, None);
    assert_eq!(b[1].command_line.as_deref(), Some("ls"));
    assert_eq!(b[1].facts.parent, Some(b[0].facts.cmd), "under `ssh host`");
    assert_eq!(e.len(), 1, "{got:?}");
    assert_eq!(e[0].facts.capture, b[1].facts.capture);
    assert_eq!(e[0].outcome.state, EndState::Finished);
    assert_eq!(e[0].exit_code, Some(0));
    out(
        &td,
        p,
        &format!("exit\r\nclosed\r\n{}{}$ ", sg("D;7"), sg("A")),
    );
    let got = capture_until(&log, 1);
    let (b2, e2) = begins_ends(&got);
    assert!(b2.is_empty(), "{got:?}");
    assert_eq!(e2.len(), 1, "{got:?}");
    assert_eq!(e2[0].facts.capture, b[0].facts.capture);
    assert_eq!(e2[0].outcome.state, EndState::Finished);
    assert_eq!(e2[0].exit_code, Some(7));
    // The pane's own record ring: one command, `ssh host`, with its end.
    let r = ask_until(&c, p, "the end of ssh", |r| {
        r.records.first().is_some_and(|x| x.ended_ms.is_some())
    });
    assert_eq!(r.records.len(), 1, "{r:?}");
    assert_eq!(r.records[0].command.as_deref(), Some("ssh host"));
    assert_eq!(r.records[0].state, CommandState::Finished);
    assert_eq!(r.records[0].exit_code, Some(7));
}

/// Broken, this shows a pane of the daemon whose shell does not sign
/// changed by the rule: the host's prompt still ends `ssh host` as before.
#[test]
fn a_daemon_pane_without_the_secret_follows_every_mark_as_before() {
    use crabitty_core::events::EndState;
    let td = daemon();
    let log = td
        .ports()
        .host
        .as_ref()
        .expect("the plugin host")
        .command_log();
    log.attach();
    let c = td.connect();
    let (_, p) = session(&c, "work");
    assert!(td.scripts().jobs_report(p).is_none(), "no secret");
    let key = "0123456789abcdef0123456789abcdef";
    let sg = |k: &str| format!("\x1b]133;{k};k={key}\x07");
    out(
        &td,
        p,
        &format!("{}$ {}ssh host\r\n{}", sg("A"), sg("B"), sg("C")),
    );
    out(&td, p, &format!("{A}h$ {B}ls\r\n{C}a b\r\n{D0}"));
    let got = capture_until(&log, 4);
    let (b, e) = begins_ends(&got);
    assert_eq!(b.len(), 2, "{got:?}");
    assert!(b.iter().all(|x| x.facts.parent.is_none()));
    assert_eq!(e.len(), 2, "{got:?}");
    assert_eq!(e[0].command.as_deref(), Some("ssh host"));
    assert_eq!(e[0].outcome.state, EndState::Superseded);
    assert_eq!(e[1].outcome.state, EndState::Finished);
}

/// A plugin host that only notes which commands started.
#[derive(Clone, Default)]
struct Starts(std::sync::Arc<std::sync::Mutex<Vec<crabitty_core::plugins::CommandStart>>>);

impl crabitty_core::plugins::PluginBridge for Starts {
    fn start(
        &mut self,
        _: crabitty_core::plugins::BridgeStart,
    ) -> Result<(), crabitty_core::plugins::BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> std::sync::Arc<crabitty_core::plugins::Contributions> {
        std::sync::Arc::default()
    }
    fn run_action(
        &mut self,
        a: &crabitty_config::ActionRef,
        _: crabitty_core::plugins::Invocation,
    ) -> Result<(), crabitty_core::action::ActionError> {
        Err(crabitty_core::action::ActionError::Unknown(a.id().into()))
    }
    fn ui_event(&mut self, _: &str, _: crabitty_core::plugins::UiEvent) {}
    fn core_event(&mut self, _: crabitty_core::plugins::CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<crabitty_core::plugins::PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
    fn command_started(&mut self, start: crabitty_core::plugins::CommandStart) {
        self.0.lock().unwrap().push(start);
    }
}

impl crabitty_core::plugins::BridgeFactory for Starts {
    fn create(
        &self,
        _: &crabitty_core::plugins::PluginsConfig,
    ) -> Box<dyn crabitty_core::plugins::PluginBridge> {
        Box::new(self.clone())
    }
}

/// Broken, a command that starts on another computer would be announced to
/// plugins with the last folder of this one (an agent started over ssh
/// would be recorded as run here), or one that starts here would lose its
/// folder.
#[test]
fn a_command_that_starts_on_another_computer_has_no_local_folder() {
    use crabitty_session_proto::intent::IntentOutcome;
    use crabitty_session_proto::remote::SshMarks;
    let starts = Starts::default();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        plugin_factory: Some(std::sync::Arc::new(starts.clone())),
        ..TestOptions::default()
    })
    .unwrap();
    let plugins = td.ports().host.clone().expect("the plugin host");
    plugins.session_activity(1);
    let c = td.connect();
    let (_, p) = session(&c, "work");
    let started = |p: PaneId, line: &str| -> Option<String> {
        out(&td, p, &format!("{A}$ {B}{line}\r\n{C}"));
        let find = || {
            let all = starts.0.lock().unwrap();
            all.iter()
                .find(|s| s.pane.0 == p.0 && s.command_line.as_deref() == Some(line))
                .map(|s| s.cwd.clone())
        };
        eventually("the started command", || find().is_some());
        let cwd = find().unwrap();
        out(&td, p, D0);
        cwd
    };
    out(&td, p, &folder_report("/srv/app"));
    assert_eq!(started(p, "here"), Some(abs("/srv/app")));
    out(&td, p, "\x1b]7;file://far.example/home/guest\x07");
    assert_eq!(started(p, "there"), None);
    out(&td, p, &folder_report("/srv/app/src"));
    assert_eq!(started(p, "back"), Some(abs("/srv/app/src")));
    // A pane the daemon connected with ssh, whose shell reports nothing.
    assert!(matches!(
        open_ssh(&c, 1, connection(SshMarks::Posix)),
        IntentOutcome::Applied { .. }
    ));
    let far = *td.scripts().started().last().unwrap();
    assert_ne!(far, p);
    assert_eq!(started(far, "remote"), None);
}
