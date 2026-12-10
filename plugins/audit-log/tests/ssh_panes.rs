//! A pane this terminal opened with ssh (plugin API 1.6 `pane-via`): the
//! recorder keeps the latest facts of each such pane and writes them as a
//! `remote` record right after each `begin` and right after each slice's
//! `output`, with the marks mode current then; nothing for other panes;
//! the facts are bounded, cleaned, and forgotten when the pane closes.
//! The record list folds the `remote` records into a badge on their rows.

mod common;

use common::*;
use crabitty_plugin_audit_log::clock::{Clock, LocalTime, ManualClock};
use crabitty_plugin_audit_log::describe::{GapReason, SSH_MANAGER};
use crabitty_plugin_audit_log::frames;
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::outstore::{self, OutStore};
use crabitty_plugin_audit_log::pager::{self, Chain, Cursor, PAGE_ROWS, View};
use crabitty_plugin_audit_log::record::{self, Record, body, body2};
use crabitty_plugin_audit_log::recorder::{MAX_VIAS, Recorder};
use crabitty_plugin_audit_log::service::Filter;
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{Failpoint, MemStore, Store};
use crabitty_plugin_audit_log::verify::Options;
use crabitty_plugin_audit_log::wit::{Event, ListRow};
use crabitty_plugin_rpc::capture::{
    CaptureEvent, CommandBegin, CommandEnd, EndState, OutputData, SliceBegin, SliceFinish,
};
use crabitty_plugin_rpc::hosts::PaneVia;

const RUN: &str = "00000000000000aa";

/// The stores of one data folder, in memory.
struct Rig {
    log: MemStore,
    files: MemStore,
    spool: MemStore,
    clock: ManualClock,
}

impl Rig {
    fn new() -> Self {
        Self {
            log: MemStore::new(),
            files: MemStore::new(),
            spool: MemStore::new(),
            clock: ManualClock::new(T0 + 1000),
        }
    }

    /// A recorder of run [`RUN`] over the rig (format 2), output attached
    /// and switched on.
    fn recorder(&self, s: Settings) -> Recorder {
        let (log, recovery) = AuditLog::open(
            Box::new(self.log.clone()),
            Box::new(self.clock.clone()),
            LogConfig::default(),
            Some(signer()),
        )
        .unwrap();
        let mut r = Recorder::new(
            log,
            Box::new(MemStore::new()),
            Box::new(self.clock.clone()),
            s,
        );
        // The run the host names in its events: the verifier then follows
        // its commands (a `remote` record naming no running command is a
        // finding).
        r.set_identity(body2::Identity {
            run: RUN.into(),
            host_kind: "gui".into(),
            instance: "primary".into(),
            ..Default::default()
        });
        r.start("1.6.0", &recovery, &KeyState::Loaded(signer()));
        let id = r.log.chain_id().unwrap().to_owned();
        let out = OutStore::open(
            Box::new(self.files.clone()),
            Box::new(self.spool.clone()),
            &id,
        )
        .unwrap();
        r.attach_output(out, None, None);
        r.set_capture_active(true);
        r
    }

    fn records(&self) -> Vec<Record> {
        let mut out = Vec::new();
        for (_, data) in segs(&self.log) {
            for l in data.split(|&b| b == b'\n') {
                if let Ok(r) = record::parse_line(l) {
                    out.push(r);
                }
            }
        }
        out
    }

    /// The kinds of the records about panes, in chain order, with the
    /// command count (`remote`, `begin`, `command`) or the slice start
    /// (`output`).
    fn trail(&self) -> Vec<(String, u64)> {
        self.records()
            .into_iter()
            .filter(|r| matches!(r.kind.as_str(), "begin" | "remote" | "command" | "output"))
            .map(|r| {
                let n = match r.kind.as_str() {
                    "output" => r.u64("from").unwrap_or(0),
                    "remote" if r.u64("cmd") == Some(0) => r.u64("from").unwrap_or(0),
                    _ => r.u64("cmd").unwrap_or(0),
                };
                (r.kind.clone(), n)
            })
            .collect()
    }

    fn remotes(&self) -> Vec<body2::Remote> {
        self.records()
            .iter()
            .filter(|r| r.kind == "remote")
            .map(|r| body2::Remote::decode(r).expect("every remote record decodes"))
            .collect()
    }

    /// The chain verifies, with no finding (no `remote` record names a
    /// command that is not running).
    fn verifies(&self) {
        let r = check(&segs(&self.log), &Options::default());
        assert!(r.ok(), "{r}");
        assert_eq!(r.findings_total, 0, "{r}");
    }
}

fn via(pane: u64, alias: &str, marks: &str) -> PaneVia {
    PaneVia {
        run: RUN.into(),
        pane,
        alias: alias.into(),
        env: None,
        target: Some(format!("alice@{alias}.example:22")),
        jump: None,
        group: Some("clients".into()),
        marks: marks.into(),
        source: SSH_MANAGER.into(),
    }
}

fn begin(capture: u64, pane: u64, cmd: u64, command: &str) -> CaptureEvent {
    CaptureEvent::Begin(Box::new(CommandBegin {
        capture,
        run: RUN.into(),
        pane,
        tab: 1,
        window: 1,
        cmd,
        command: Some(command.into()),
        cwd: Some("/srv".into()),
        host: Some("claimed-by-the-host".into()),
        started: T0 + 1000,
        cols: 80,
        rows: 24,
        ..CommandBegin::default()
    }))
}

fn end(capture: u64, pane: u64) -> CaptureEvent {
    CaptureEvent::End(CommandEnd {
        capture,
        pane,
        state: EndState::Finished,
        exit: Some(0),
        finished: T0 + 2000,
        total_bytes: 0,
        typed_by: vec![],
    })
}

fn slice(capture: u64, pane: u64, from: u64) -> CaptureEvent {
    CaptureEvent::Slice(SliceBegin {
        capture,
        pane,
        run: RUN.into(),
        started: from,
        cols: 80,
        rows: 24,
    })
}

fn slice_data(capture: u64, pane: u64, bytes: &[u8]) -> CaptureEvent {
    CaptureEvent::Data(OutputData {
        capture,
        pane,
        ms: 1,
        bytes: bytes.to_vec(),
    })
}

fn slice_end(capture: u64, pane: u64, bytes: u64) -> CaptureEvent {
    CaptureEvent::SliceEnd(SliceFinish {
        capture,
        pane,
        finished: T0 + 900,
        total_bytes: bytes,
    })
}

/// A batch of capture events, then the records their ends hold are
/// written (as two seconds later, or at the pane's next command).
fn cap(r: &mut Recorder, batch: &[CaptureEvent]) {
    r.on_capture(batch);
    r.write_held();
}

fn t(kind: &str, n: u64) -> (String, u64) {
    (kind.to_owned(), n)
}

// Broken, this would show a command of an ssh pane without its `remote`
// record, the record in another place than right after its `begin` (the
// index and the verifier look for it there), a `remote` record for a pane
// the terminal did not open with ssh, or a chain that no longer verifies.
#[test]
fn a_pane_with_facts_gets_begin_remote_command_in_order() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default());
    assert_eq!(r.on_pane_via(&[via(9, "web1", body2::MARKS_INJECTED)]), 1);
    cap(&mut r, &[begin(1, 9, 1, "uname -a"), end(1, 9)]);
    // A pane without facts: no `remote` record.
    cap(&mut r, &[begin(2, 4, 1, "ls"), end(2, 4)]);
    cap(&mut r, &[begin(3, 9, 2, "df -h"), end(3, 9)]);
    assert_eq!(
        rig.trail(),
        [
            t("begin", 1),
            t("remote", 1),
            t("command", 1),
            t("begin", 1),
            t("command", 1),
            t("begin", 2),
            t("remote", 2),
            t("command", 2),
        ]
    );
    let rem = rig.remotes();
    assert_eq!(rem.len(), 2);
    for x in &rem {
        assert_eq!((x.run.as_str(), x.pane, x.from), (RUN, 9, None));
        assert_eq!(x.via.alias, "web1");
        assert_eq!(x.via.target.as_deref(), Some("alice@web1.example:22"));
        assert_eq!(x.via.group.as_deref(), Some("clients"));
        assert_eq!(x.via.marks, body2::MARKS_INJECTED);
        assert_eq!(x.via.source, SSH_MANAGER);
        assert_eq!(x.parent_cmd, None);
    }
    // What the host claimed stays in the command record, apart.
    let c = rig
        .records()
        .into_iter()
        .find(|x| x.kind == "command")
        .unwrap();
    assert_eq!(c.str("host"), Some("claimed-by-the-host"));
    rig.verifies();
}

// Broken, this would show a slice of an ssh pane stored without its
// `remote` record, the record before the `output` instead of right after
// it, or with another start than the slice's (the index labels the slice
// by its start and could not find it).
#[test]
fn a_slice_gets_output_then_remote_with_its_own_start() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default());
    r.on_pane_via(&[via(9, "web1", body2::MARKS_FALLBACK_ENTER)]);
    let from = T0 + 100;
    cap(
        &mut r,
        &[
            slice(40, 9, from),
            slice_data(40, 9, b"$ ls\r\nfile\r\n"),
            slice_end(40, 9, 12),
        ],
    );
    // A slice of a pane without facts: no `remote` record.
    cap(
        &mut r,
        &[
            slice(41, 5, from + 1),
            slice_data(41, 5, b"x"),
            slice_end(41, 5, 1),
        ],
    );
    assert_eq!(
        rig.trail(),
        [t("output", from), t("remote", from), t("output", from + 1)]
    );
    let rem = rig.remotes();
    assert_eq!(rem.len(), 1);
    assert_eq!((rem[0].cmd, rem[0].from), (0, Some(from)));
    assert_eq!(rem[0].via.marks, body2::MARKS_FALLBACK_ENTER);
    let o = rig
        .records()
        .into_iter()
        .find(|x| x.kind == "output")
        .unwrap();
    assert_eq!(o.str("out_state"), Some("stored"));
    rig.verifies();
}

// Broken, this would show facts that arrive while a command runs written
// for that command (its `begin` was written without them), or a change of
// the marks mode rewriting a record already written instead of applying
// from the next `begin` or slice.
#[test]
fn facts_and_a_mode_change_apply_from_the_next_record() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default());
    // The first command started before the facts came.
    cap(&mut r, &[begin(1, 9, 1, "top")]);
    r.on_pane_via(&[via(9, "web1", body2::MARKS_INJECTED)]);
    cap(&mut r, &[end(1, 9)]);
    cap(&mut r, &[begin(2, 9, 2, "make")]);
    // The marks fail while `make` runs: its record stays as written.
    r.on_pane_via(&[via(9, "web1", body2::MARKS_FALLBACK_ENTER)]);
    cap(&mut r, &[end(2, 9)]);
    cap(&mut r, &[begin(3, 9, 3, "ls"), end(3, 9)]);
    cap(
        &mut r,
        &[
            slice(40, 9, T0 + 50),
            slice_data(40, 9, b"$ "),
            slice_end(40, 9, 2),
        ],
    );
    assert_eq!(
        rig.trail(),
        [
            t("begin", 1),
            t("command", 1),
            t("begin", 2),
            t("remote", 2),
            t("command", 2),
            t("begin", 3),
            t("remote", 3),
            t("command", 3),
            t("output", T0 + 50),
            t("remote", T0 + 50),
        ]
    );
    let marks: Vec<String> = rig.remotes().into_iter().map(|x| x.via.marks).collect();
    assert_eq!(
        marks,
        [
            body2::MARKS_INJECTED,
            body2::MARKS_FALLBACK_ENTER,
            body2::MARKS_FALLBACK_ENTER
        ]
    );
    rig.verifies();
}

// Broken, this would show the facts of a closed pane kept (memory that
// grows with every ssh pane opened, or a later pane with the same number
// labelled with them), the table growing past its bound when panes are
// opened and never closed, or the newest pane's facts dropped.
#[test]
fn facts_are_forgotten_at_pane_end_and_stay_bounded() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default());
    r.on_pane_via(&[via(9, "web1", body2::MARKS_INJECTED)]);
    let from = T0 + 100;
    // A slice still open when the pane closes is written with the facts.
    cap(&mut r, &[slice(40, 9, from), slice_data(40, 9, b"bye\r\n")]);
    r.on_events(&[Event::PaneClosed(9)]);
    assert!(r.via_of(RUN, 9).is_none());
    assert_eq!(r.via_count(), 0);
    assert_eq!(rig.trail(), [t("output", from), t("remote", from)]);
    cap(&mut r, &[begin(1, 9, 1, "ls"), end(1, 9)]);
    assert_eq!(rig.remotes().len(), 1, "nothing for the closed pane");

    // 10 000 panes opened with ssh; every second one closes.
    for p in 1..=10_000u64 {
        r.on_pane_via(&[via(100 + p, "web1", body2::MARKS_PLAIN)]);
        if p % 2 == 0 {
            r.on_events(&[Event::PaneClosed(100 + p)]);
        }
        assert!(r.via_count() <= MAX_VIAS, "{}", r.via_count());
    }
    assert!(r.via_of(RUN, 100 + 10_000).is_none(), "closed");
    assert!(r.via_of(RUN, 100 + 9_999).is_some(), "the newest is kept");
    assert!(r.via_of(RUN, 101).is_none(), "the oldest went first");
    // The table was full when pane 10 100 opened (the oldest went to make
    // room), and that pane closed after: one place is free.
    assert_eq!(r.via_count(), MAX_VIAS - 1);
    // One more pane fills it again; the next one after it makes room by
    // forgetting the oldest, never by growing past the bound.
    r.on_pane_via(&[via(20_001, "web1", body2::MARKS_PLAIN)]);
    assert_eq!(r.via_count(), MAX_VIAS);
    r.on_pane_via(&[via(20_002, "web1", body2::MARKS_PLAIN)]);
    assert_eq!(r.via_count(), MAX_VIAS);
    assert!(r.via_of(RUN, 20_002).is_some(), "the newest is kept");
    // One batch larger than the host ever sends is cut to its bound.
    let big: Vec<PaneVia> = (0..1000)
        .map(|i| via(50_000 + i, "web2", body2::MARKS_PLAIN))
        .collect();
    assert_eq!(
        r.on_pane_via(&big),
        crabitty_plugin_rpc::hosts::MAX_VIA_BATCH
    );
    assert!(r.via_count() <= MAX_VIAS);
    rig.verifies();
}

// Broken, this would show a malformed `pane-via` (a bad alias, marks,
// run or source, control characters, over-long text) written into the
// chain, replacing good facts, or written as a `remote` record that a
// reader cannot decode.
#[test]
fn a_malformed_event_writes_nothing_wrong() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default());
    let bad_alias = via(5, "-oProxyCommand=sh", body2::MARKS_INJECTED);
    let mut ctl_alias = via(6, "web1", body2::MARKS_INJECTED);
    ctl_alias.alias = "web1\u{1b}]0;x\u{7}".into();
    let mut long_alias = via(7, "web1", body2::MARKS_INJECTED);
    long_alias.alias = "a".repeat(10_000);
    let bad_marks = via(8, "web1", "always");
    let mut bad_run = via(8, "web1", body2::MARKS_INJECTED);
    bad_run.run = "../../etc".into();
    let mut bad_source = via(8, "web1", body2::MARKS_INJECTED);
    bad_source.source = "Some Plugin\u{1b}".into();
    let kept = r.on_pane_via(&[
        bad_alias, ctl_alias, long_alias, bad_marks, bad_run, bad_source,
    ]);
    assert_eq!(kept, 0);
    assert_eq!(r.via_count(), 0);

    // Good facts, then a malformed update: the good ones stay.
    r.on_pane_via(&[via(9, "web1", body2::MARKS_INJECTED)]);
    let mut worse = via(9, "web1", body2::MARKS_PLAIN);
    worse.marks = "plain\n".into();
    assert_eq!(r.on_pane_via(&[worse]), 0);
    // Texts that are kept are cleaned and cut.
    let mut noisy = via(10, "web3", body2::MARKS_INJECTED);
    noisy.target = Some(format!("bob@web3\u{1b}[31m\u{202e}:22{}", "z".repeat(2000)));
    noisy.jump = Some("j\u{0}ump".into());
    noisy.group = Some("g".repeat(500));
    noisy.env = Some("wsl:Ubuntu".into());
    assert_eq!(r.on_pane_via(&[noisy]), 1);

    for (i, pane) in [5u64, 6, 7, 8, 9, 10].into_iter().enumerate() {
        let c = i as u64 + 1;
        cap(&mut r, &[begin(c, pane, 1, "id"), end(c, pane)]);
    }
    let rem = rig.remotes();
    assert_eq!(rem.len(), 2, "{rem:?}");
    assert_eq!((rem[0].pane, rem[0].via.marks.as_str()), (9, "injected"));
    let x = &rem[1];
    assert_eq!(x.pane, 10);
    let target = x.via.target.as_deref().unwrap();
    assert!(target.starts_with("bob@web3[31m:22"), "{target}");
    assert!(target.len() <= body2::MAX_TARGET);
    assert_eq!(x.via.jump.as_deref(), Some("jump"));
    assert!(x.via.group.as_deref().unwrap().len() <= body2::MAX_GROUP);
    assert_eq!(x.via.env.as_deref(), Some("wsl:Ubuntu"));
    for rec in rig.records() {
        let line = rec.to_line();
        assert!(!line.contains("ProxyCommand"), "{line}");
    }
    for x in &rem {
        let v = &x.via;
        for s in [
            Some(&v.alias),
            v.target.as_ref(),
            v.jump.as_ref(),
            v.group.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            assert!(
                !s.chars().any(|c| c.is_control() || c == '\u{202e}'),
                "{s:?}"
            );
        }
    }
    rig.verifies();
}

// Broken, this would show slices of a pane without command marks stored,
// or `remote` records written for them, although the setting "Store
// output of panes without shell integration" is off.
#[test]
fn with_unmarked_output_off_no_slice_and_no_remote() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings {
        output_unmarked: false,
        ..Settings::default()
    });
    r.on_pane_via(&[via(9, "web1", body2::MARKS_FALLBACK_ENTER)]);
    cap(
        &mut r,
        &[
            slice(40, 9, T0 + 100),
            slice_data(40, 9, b"$ ls\r\n"),
            slice_end(40, 9, 6),
        ],
    );
    assert!(rig.trail().is_empty(), "{:?}", rig.trail());
    assert!(rig.spool.list().unwrap().is_empty());
    // A command of the same pane still gets its facts.
    cap(&mut r, &[begin(1, 9, 1, "ls"), end(1, 9)]);
    assert_eq!(
        rig.trail(),
        [t("begin", 1), t("remote", 1), t("command", 1)]
    );
    rig.verifies();
}

// Broken, this would show a slice's frame left in the output file when
// its `output` record could not be written after a `write-failed` gap
// (the frame then names nothing), or a `remote` record written for an
// `output` or `begin` record that is not in the chain.
#[test]
fn a_record_not_written_takes_its_frame_and_its_remote_with_it() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default());
    r.on_pane_via(&[
        via(9, "web1", body2::MARKS_FALLBACK_ENTER),
        via(1, "web2", body2::MARKS_INJECTED),
    ]);
    cap(
        &mut r,
        &[slice(40, 9, T0 + 100), slice_data(40, 9, b"$ ls\r\n")],
    );
    // The `begin` of a command cannot be written (the disk was full
    // once): neither is its `remote` record.
    rig.log.set_failpoint(Failpoint {
        after_bytes: Some(0),
        transient: true,
        ..Failpoint::default()
    });
    r.on_capture(&[begin(1, 1, 1, "make")]);
    assert!(rig.trail().is_empty(), "{:?}", rig.trail());
    // The next record is the `write-failed` gap; the disk fills again
    // right after it, so the slice's `output` record is not written.
    let gap = body::gap(
        GapReason::WriteFailed.as_str(),
        Some(1),
        vec![],
        "records could not be written",
    )
    .at(record::V2)
    .unwrap();
    let gap_len = Record::new(r.log.next_seq(), rig.clock.now_ms(), [0; 32], &gap)
        .to_line()
        .len() as u64
        + 1;
    rig.log.set_failpoint(Failpoint {
        after_bytes: Some(gap_len),
        transient: true,
        ..Failpoint::default()
    });
    r.on_capture(&[slice_end(40, 9, 6)]);
    let kinds: Vec<String> = rig.records().into_iter().map(|x| x.kind).collect();
    assert!(kinds.iter().any(|k| k == "gap"), "{kinds:?}");
    assert!(rig.trail().is_empty(), "{:?}", rig.trail());
    // Nothing names the frame: it was cut off its file again.
    for name in rig.files.list().unwrap() {
        if outstore::OutName::parse(&name).is_some() {
            assert_eq!(
                rig.files.len(&name).unwrap(),
                frames::FILE_HEADER as u64,
                "{name}"
            );
        }
    }
    let r2 = check(&segs(&rig.log), &Options::default());
    assert!(r2.ok(), "{r2}");
}

/// Every row of the record list, all pages, newest first.
fn rows(store: &MemStore, filter: &Filter) -> Vec<ListRow> {
    let local = LocalTime::fixed(0);
    let view = View {
        filter,
        local: &local,
        now: T0 + 10_000,
        running: None,
    };
    let chains = [Chain {
        name: "log2",
        store,
        foreign: &[],
    }];
    let mut out = Vec::new();
    let mut at: Option<Cursor> = None;
    loop {
        let p = pager::page(&chains, at.as_ref(), &view, PAGE_ROWS).unwrap();
        out.extend(p.rows);
        match p.next {
            Some(c) => at = Some(c),
            None => return out,
        }
    }
}

// Broken, this would show each `remote` record as a row of its own beside
// its command in the ordinary record list (two rows a command), or the
// rows of an ssh pane without the badge naming the alias the terminal
// connected to (or other rows with it).
#[test]
fn the_record_list_has_one_row_a_command_with_its_badge() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default());
    r.on_pane_via(&[via(9, "web1", body2::MARKS_INJECTED)]);
    cap(&mut r, &[begin(1, 9, 1, "uname -a"), end(1, 9)]);
    cap(&mut r, &[begin(2, 9, 2, "df -h"), end(2, 9)]);
    cap(&mut r, &[begin(3, 4, 1, "ls"), end(3, 4)]);
    let list = rows(&rig.log, &Filter::default());
    let badge = pager::via_badge("web1");
    assert_eq!(badge, "web1 via ssh");
    let commands: Vec<&ListRow> = list
        .iter()
        .filter(|x| x.detail.as_deref().is_some_and(|d| d.contains("pane ")))
        .collect();
    assert_eq!(commands.len(), 3, "one row a command: {list:#?}");
    assert_eq!(
        commands
            .iter()
            .filter(|x| x.badges.contains(&badge))
            .count(),
        2,
        "{commands:#?}"
    );
    assert!(
        !list
            .iter()
            .any(|x| x.title.starts_with("Connected with ssh")),
        "{list:#?}"
    );
    // One row for the run besides the commands.
    assert_eq!(list.len(), 4, "{list:#?}");
    // The full list shows the `remote` records themselves.
    let all = rows(
        &rig.log,
        &Filter {
            housekeeping: true,
            ..Filter::default()
        },
    );
    assert_eq!(
        all.iter()
            .filter(|x| x.title == "Connected with ssh to web1")
            .count(),
        2,
        "{all:#?}"
    );
}
