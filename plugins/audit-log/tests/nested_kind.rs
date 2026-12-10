//! Commands inside another command (FORMAT.md version 2, revision 3): the
//! recorder writes a `nested` record after the `begin` of a command that
//! begins while another command of its pane runs, a verifier of revision 2
//! accepts the kind, the index carries the parent to the rows, a search
//! shows the badge, and the pane's timeline lists the entries after the
//! command they ran inside.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{T0, check, segs, signer, temp_dir};

use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::describe::GapReason;
use crabitty_plugin_audit_log::index::flag;
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::outstore::OutStore;
use crabitty_plugin_audit_log::query::{self, At, Engine, Filter, NoOutput, RowParent};
use crabitty_plugin_audit_log::record::{self, Record, body2};
use crabitty_plugin_audit_log::recorder::Recorder;
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{DirStore, MemStore};
use crabitty_plugin_audit_log::verify::{self, Mode, Options};
use crabitty_plugin_rpc::capture::{CaptureEvent, CommandBegin, CommandEnd, EndState};

const RUN: &str = "00000000000000aa";

fn begin_ev(capture: u64, pane: u64, cmd: u64, command: &str) -> CaptureEvent {
    CaptureEvent::Begin(Box::new(CommandBegin {
        capture,
        run: RUN.into(),
        pane,
        tab: 1,
        window: 1,
        cmd,
        command: Some(command.into()),
        cwd: Some("/srv".into()),
        started: T0 + 1000,
        cols: 80,
        rows: 24,
        ..CommandBegin::default()
    }))
}

fn end_ev(capture: u64, pane: u64, exit: i32) -> CaptureEvent {
    CaptureEvent::End(CommandEnd {
        capture,
        pane,
        state: EndState::Finished,
        exit: Some(exit),
        finished: T0 + 2000,
        total_bytes: 0,
        typed_by: vec![],
    })
}

fn recorder(store: &MemStore) -> Recorder {
    recorder_with(store, false)
}

/// A recorder; with `output`, commands' output is stored (in a store of
/// its own) and a command's record waits for the pane's next command line.
fn recorder_with(store: &MemStore, output: bool) -> Recorder {
    let clock = ManualClock::new(T0 + 1000);
    let (log, recovery) = AuditLog::open(
        Box::new(store.clone()),
        Box::new(clock.clone()),
        LogConfig::default(),
        Some(signer()),
    )
    .unwrap();
    let mut r = Recorder::new(
        log,
        Box::new(MemStore::new()),
        Box::new(clock),
        Settings::default(),
    );
    r.set_identity(body2::Identity {
        run: RUN.into(),
        host_kind: "gui".into(),
        instance: "primary".into(),
        ..Default::default()
    });
    r.start("1.6.0", &recovery, &KeyState::Loaded(signer()));
    if output {
        let id = r.log.chain_id().unwrap().to_owned();
        let out =
            OutStore::open(Box::new(MemStore::new()), Box::new(MemStore::new()), &id).unwrap();
        r.attach_output(out, None, None);
        r.set_capture_active(true);
    }
    r
}

fn records(store: &MemStore) -> Vec<Record> {
    let mut out = Vec::new();
    for (_, data) in segs(store) {
        for l in data.split(|&b| b == b'\n') {
            if let Ok(r) = record::parse_line(l) {
                out.push(r);
            }
        }
    }
    out
}

/// The records about commands, in chain order, with their count.
fn trail(store: &MemStore) -> Vec<(String, u64)> {
    records(store)
        .into_iter()
        .filter(|r| matches!(r.kind.as_str(), "begin" | "nested" | "command"))
        .map(|r| (r.kind.clone(), r.u64("cmd").unwrap_or(0)))
        .collect()
}

fn t(kind: &str, n: u64) -> (String, u64) {
    (kind.to_owned(), n)
}

/// The events of [`a_command_that_begins_while_another_runs_is_recorded_inside_it`]:
/// `ssh host` in pane 3 with `ls` and `df -h` inside it, `make` in pane 4
/// at the same time, and the pane's own `true` after `ssh` ended.
fn feed_ssh_with_entries(r: &mut Recorder) {
    r.on_capture(&[begin_ev(1, 3, 1, "ssh host")]);
    r.on_capture(&[begin_ev(2, 3, 2, "ls"), end_ev(2, 3, 0)]);
    // Another pane's command at the same time is its own.
    r.on_capture(&[begin_ev(3, 4, 1, "make"), end_ev(3, 4, 2)]);
    r.on_capture(&[begin_ev(4, 3, 3, "df -h"), end_ev(4, 3, 0)]);
    r.on_capture(&[end_ev(1, 3, 7)]);
    // The pane's next command of its own.
    r.on_capture(&[begin_ev(5, 3, 4, "true"), end_ev(5, 3, 0)]);
    r.write_held();
}

fn nested_and_verified(store: &MemStore) {
    let nested: Vec<body2::Nested> = records(store)
        .iter()
        .filter(|x| x.kind == "nested")
        .map(|x| body2::Nested::decode(x).expect("every nested record decodes"))
        .collect();
    assert_eq!(nested.len(), 2);
    assert!(
        nested
            .iter()
            .all(|n| n.pane == 3 && n.parent_cmd == 1 && n.run == RUN)
    );
    let report = check(&segs(store), &Options::default());
    assert!(report.ok(), "{report}");
    assert_eq!(report.unknown_kinds, 0, "{report}");
}

#[test]
fn a_command_that_begins_while_another_runs_is_recorded_inside_it() {
    // Broken, this shows an entry under `ssh host` recorded without the
    // command it ran inside, the record somewhere else than right after
    // its `begin`, a command of another pane labelled, a command's record
    // out of the order the commands ended in when no output is stored, or
    // a chain that no longer verifies.
    let store = MemStore::new();
    let mut r = recorder(&store);
    feed_ssh_with_entries(&mut r);
    // Without stored output nothing is held: each command's record is
    // written when it ends, so the chain reads in the order things
    // happened (pane 3's `ls` ended before pane 4's `make` began).
    assert_eq!(
        trail(&store),
        [
            t("begin", 1),
            t("begin", 2),
            t("nested", 2),
            t("command", 2),
            t("begin", 1),
            t("command", 1),
            t("begin", 3),
            t("nested", 3),
            t("command", 3),
            t("command", 1),
            t("begin", 4),
            t("command", 4),
        ]
    );
    nested_and_verified(&store);
}

#[test]
fn with_output_stored_an_entrys_record_waits_for_its_panes_next_line() {
    // Broken, this shows the `nested` record moved away from its `begin`
    // by the records held for output, a held entry or command taken as the
    // parent of the pane's next command, a held record written before the
    // pane's next command line (whose secrets its output could not hide
    // then) or never, or a chain that no longer verifies.
    let store = MemStore::new();
    let mut r = recorder_with(&store, true);
    feed_ssh_with_entries(&mut r);
    // A command's record waits for the next command line of its own pane
    // (pane 4's `make` has none: written at the end, before `true`, which
    // ended after it).
    assert_eq!(
        trail(&store),
        [
            t("begin", 1),
            t("begin", 2),
            t("nested", 2),
            t("begin", 1),
            t("command", 2),
            t("begin", 3),
            t("nested", 3),
            t("command", 3),
            t("command", 1),
            t("begin", 4),
            t("command", 1),
            t("command", 4),
        ]
    );
    nested_and_verified(&store);
}

#[test]
fn after_command_events_were_lost_no_parent_is_guessed() {
    // Broken, this shows a command whose end the host may have lost
    // taken as the parent of the pane's later commands: every one of them
    // would be shown inside it.
    let store = MemStore::new();
    let mut r = recorder(&store);
    r.on_capture(&[begin_ev(1, 3, 1, "vi notes")]);
    r.lost_detail(vec!["commands".into()], 1, GapReason::QueueFull);
    r.on_capture(&[begin_ev(2, 3, 2, "ls"), end_ev(2, 3, 0)]);
    r.write_held();
    assert!(!trail(&store).iter().any(|(k, _)| k == "nested"));
    // The terminal not following marks (a host limit) loses no end.
    let store = MemStore::new();
    let mut r = recorder(&store);
    r.on_capture(&[begin_ev(1, 3, 1, "ssh host")]);
    r.lost_detail(vec!["commands".into()], 4, GapReason::HostLimit);
    r.on_capture(&[begin_ev(2, 3, 2, "ls"), end_ev(2, 3, 0)]);
    r.write_held();
    assert!(trail(&store).contains(&t("nested", 2)));
}

#[test]
fn a_nested_record_is_strict_and_a_verifier_of_revision_2_accepts_it() {
    // Broken, this shows a malformed `nested` record read as one, or a
    // verifier of the revision before (every build out there) refusing a
    // chain with the new kind or no longer checking its place.
    let b = body2::Begin {
        run: RUN.into(),
        pane: 3,
        cmd: 2,
        ..Default::default()
    };
    assert!(body2::Nested::under(&b, 0).is_none());
    assert!(body2::Nested::under(&b, 2).is_none(), "not inside itself");
    let n = body2::Nested::under(&b, 1).expect("an entry");
    let line = Record::new(5, T0, [0; 32], &body2::nested(&n)).to_line();
    let r = record::parse_line(line.as_bytes()).unwrap();
    assert_eq!(body2::Nested::decode(&r), Ok(n.clone()));
    for bad in [
        line.replace("\"parent_cmd\":1", "\"parent_cmd\":2"),
        line.replace("\"parent_cmd\":1", "\"parent_cmd\":0"),
        line.replace(RUN, "not-a-run"),
    ] {
        if let Ok(r) = record::parse_line(bad.as_bytes()) {
            assert!(body2::Nested::decode(&r).is_err(), "{bad}");
        }
    }
    assert!(record::schema_rev(record::V2, "nested", 2).is_none());
    assert!(record::schema_rev(record::V2, "nested", record::REVISION).is_some());
    // A chain the recorder wrote, read by the rules of revision 2.
    let store = MemStore::new();
    let mut r = recorder(&store);
    r.on_capture(&[begin_ev(1, 3, 1, "ssh host")]);
    r.on_capture(&[begin_ev(2, 3, 2, "ls"), end_ev(2, 3, 0)]);
    r.on_capture(&[end_ev(1, 3, 0)]);
    r.write_held();
    let s = segs(&store);
    let old = verify::verify_segments_as_of(&s, Mode::Directory, &Options::default(), 2);
    assert!(old.ok(), "{old}");
    assert_eq!(old.unknown_kinds, 1, "{old}");
    // Its link is checked there too: taking it out breaks the chain.
    let mut t = s.clone();
    for (_, data) in &mut t {
        let lines: Vec<Vec<u8>> = common::lines(data)
            .into_iter()
            .filter(|l| !l.windows(10).any(|w| w == b"\"nested\",\""))
            .collect();
        *data = common::join(&lines);
    }
    let cut = verify::verify_segments_as_of(&t, Mode::Directory, &Options::default(), 2);
    assert!(!cut.ok(), "{cut}");
}

// ---------------------------------------------------------------- reading

/// A chain on disk: `ssh host` (cmd 1) with `ls` and `uname` inside it,
/// then `true`; the parent's end comes after its entries'.
fn chain_on_disk(data: &Path) {
    let clock = ManualClock::new(T0);
    let (mut log, _) = AuditLog::open(
        Box::new(DirStore::new(data.join("log2")).unwrap()),
        Box::new(clock.clone()),
        LogConfig {
            version: record::V2,
            ..LogConfig::default()
        },
        Some(signer()),
    )
    .unwrap();
    let who = body2::Identity {
        run: RUN.into(),
        host_kind: "gui".into(),
        instance: "primary".into(),
        ..Default::default()
    };
    log.append(&body2::session("start", "1", "0", true, &who))
        .unwrap();
    let b = |cmd: u64, line: &str, at: u64| body2::Begin {
        run: RUN.into(),
        pane: 3,
        tab: 1,
        window: 1,
        cmd,
        command: Some(line.into()),
        started: at,
        ..Default::default()
    };
    let e = |at: u64| body2::End {
        state: "finished".into(),
        exit: Some(0),
        finished: at,
        ..Default::default()
    };
    let off = body2::OutRef::off();
    let ssh = b(1, "ssh host", T0 + 10);
    log.append(&body2::begin(&ssh)).unwrap();
    log.end_batch().unwrap();
    for (cmd, line, at) in [(2, "ls", T0 + 20), (3, "uname", T0 + 30)] {
        let x = b(cmd, line, at);
        log.append(&body2::begin(&x)).unwrap();
        log.append(&body2::nested(&body2::Nested::under(&x, 1).unwrap()))
            .unwrap();
        log.append(&body2::command(&x, &e(at + 5), &off)).unwrap();
        log.end_batch().unwrap();
    }
    log.append(&body2::command(&ssh, &e(T0 + 40), &off))
        .unwrap();
    let tr = b(4, "true", T0 + 50);
    log.append(&body2::begin(&tr)).unwrap();
    log.append(&body2::command(&tr, &e(T0 + 55), &off)).unwrap();
    log.end_batch().unwrap();
}

#[test]
fn rows_carry_the_command_they_ran_inside_and_show_the_badge() {
    // Broken, this shows an entry's row without the command it ran inside
    // (no badge in the History tab), a row of the pane's own labelled, or
    // an entry found by the words of its parent's line.
    let data = temp_dir("nested-rows");
    chain_on_disk(&data);
    let mut e = Engine::new(&data, Arc::new(NoOutput));
    let page = e.search(&Filter::text("uname"), None, 100).unwrap();
    assert_eq!(page.rows.len(), 1, "{page:?}");
    let row = &page.rows[0];
    assert_eq!(
        row.parent,
        Some(RowParent {
            cmd: 1,
            command: Some("ssh host".into()),
        })
    );
    let hit = query::hit("x", row);
    assert_eq!(
        hit.badges.first().map(String::as_str),
        Some("inside ssh host")
    );
    // The parent's words find the parent, not its entries.
    let page = e.search(&Filter::text("ssh"), None, 100).unwrap();
    let found: Vec<_> = page.rows.iter().filter_map(|r| r.command.clone()).collect();
    assert_eq!(found, ["ssh host"]);
    assert_eq!(page.rows[0].parent, None);
    // Every row of `true`, the pane's own, has no parent.
    let page = e.search(&Filter::text("true"), None, 100).unwrap();
    assert!(page.rows.iter().all(|r| r.parent.is_none()));
    // A long line is cut to fit a badge.
    let long = RowParent {
        cmd: 1,
        command: Some("ssh -J bastion production-db".into()),
    };
    let badge = query::parent_badge(&long);
    assert_eq!(badge, "inside ssh -J ba");
    assert!(badge.chars().count() <= 16);
    let none = RowParent {
        cmd: 1,
        command: None,
    };
    assert_eq!(query::parent_badge(&none), "inside a command");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn the_timeline_lists_entries_right_after_the_command_they_ran_inside() {
    // Broken, this shows the entries of `ssh host` before it (their
    // records end first), between other commands, or their order lost.
    let data = temp_dir("nested-timeline");
    chain_on_disk(&data);
    let mut e = Engine::new(&data, Arc::new(NoOutput));
    let tl = e.timeline(RUN, 3, &At::Newest, 50, 0).unwrap();
    let lines: Vec<String> = tl.rows.iter().filter_map(|r| r.command.clone()).collect();
    assert_eq!(lines, ["ssh host", "ls", "uname", "true"]);
    let parents: Vec<Option<u64>> = tl
        .rows
        .iter()
        .filter(|r| r.command.is_some())
        .map(|r| r.parent.as_ref().map(|p| p.cmd))
        .collect();
    assert_eq!(parents, [None, Some(1), Some(1), None]);
    // The index rows say so too (flag and field).
    let ix = e.index("log2").unwrap();
    let mut rows = Vec::new();
    ix.rows_range(0, ix.rows(), &mut rows).unwrap();
    let labelled = rows.iter().filter(|r| r.has(flag::NESTED)).count();
    assert_eq!(labelled, 4, "the begin and command rows of both entries");
    let _ = std::fs::remove_dir_all(&data);
}
