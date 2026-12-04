//! The calls that wait, through the daemon: reading rows as they come,
//! waiting for something in a pane, running a command at a prompt; their
//! table, cancelling one, and their answers when a pane, a session, a
//! connection or the setting ends them. The test plays the shell: it
//! prints the prompt marks a shell with integration prints.

use crabitty_session_proto::command::CommandState;
use crabitty_session_proto::control::{
    Gap, OutputPartial, ReadStart, TextScope, WaitFor, WaitResult,
};
use crabitty_vt_core::grid::RowId;

use super::*;

pub(super) fn reply(c: &TestConn, call: u32) -> ControlMsg {
    c.expect("the answer to the call", |m| {
        matches!(m,
            ControlMsg::PaneRows { call: n, .. }
            | ControlMsg::PaneWaited { call: n, .. }
            | ControlMsg::PaneRan { call: n, .. }
            | ControlMsg::CallError { call: n, .. } if *n == call)
    })
}

pub(super) fn refused(m: ControlMsg) -> Refusal {
    match m {
        ControlMsg::CallError { name, .. } => name,
        other => panic!("not a refusal: {other:?}"),
    }
}

/// Sends a `PaneRead`; returns its number.
pub(super) fn read_call(
    c: &TestConn,
    pane: PaneId,
    cursor: Option<ReadCursor>,
    wait_ms: u32,
) -> u32 {
    let call = next_call();
    c.send(ControlMsg::PaneRead {
        call,
        pane,
        cursor,
        start: ReadStart::Oldest,
        max_rows: 0,
        max_bytes: 0,
        wait_ms,
    });
    call
}

struct Rows {
    gap: Option<Gap>,
    rows: Vec<String>,
    tail: Option<String>,
    cursor: ReadCursor,
    alt_screen: bool,
    exited: bool,
    timed_out: bool,
}

fn rows_of(m: ControlMsg) -> Rows {
    match m {
        ControlMsg::PaneRows {
            gap,
            rows,
            tail,
            cursor,
            alt_screen,
            exited,
            timed_out,
            ..
        } => Rows {
            gap,
            rows: rows.into_iter().map(|r| r.text).collect(),
            tail,
            cursor,
            alt_screen,
            exited,
            timed_out,
        },
        other => panic!("not rows: {other:?}"),
    }
}

/// A read that answers at once, tried again while over the rate of reads.
fn read_now(c: &TestConn, pane: PaneId, cursor: Option<ReadCursor>) -> Rows {
    loop {
        match reply(c, read_call(c, pane, cursor, 0)) {
            ControlMsg::CallError {
                name: Refusal::Limited,
                ..
            } => std::thread::sleep(Duration::from_millis(110)),
            m => return rows_of(m),
        }
    }
}

/// Sends a `PaneWait`; returns its number.
fn wait_call(c: &TestConn, pane: PaneId, until: Vec<WaitFor>, timeout_ms: u32) -> u32 {
    let call = next_call();
    c.send(ControlMsg::PaneWait {
        call,
        pane,
        until,
        timeout_ms,
    });
    call
}

fn waited(m: ControlMsg) -> (Option<u8>, WaitResult) {
    match m {
        ControlMsg::PaneWaited { met, result, .. } => (met, result),
        other => panic!("not a wait's answer: {other:?}"),
    }
}

/// Sends a `PaneRun`; returns its number.
pub(super) fn run_call(
    c: &TestConn,
    pane: PaneId,
    command: &str,
    timeout_ms: u32,
    max_output: u32,
) -> u32 {
    let call = next_call();
    c.send(ControlMsg::PaneRun {
        call,
        pane,
        command: command.into(),
        timeout_ms,
        max_output,
    });
    call
}

/// The shell prints a prompt: its start mark, `$ `, the command line mark.
fn prompt(td: &TestDaemon, p: PaneId) {
    out(td, p, &format!("{A}$ {B}"));
}

/// A shell that already ran one command: start and end marks seen, at a
/// fresh prompt. Waits until the daemon has taken the marks.
pub(super) fn shell(td: &TestDaemon, c: &TestConn, p: PaneId) {
    out(td, p, &format!("{A}$ {B}\r\n{C}{D0}"));
    prompt(td, p);
    at_prompt(c, p);
}

/// Waits until the daemon has taken the pane's marks up to a prompt (a
/// wait for a prompt is refused while no mark arrived).
fn at_prompt(c: &TestConn, p: PaneId) {
    for _ in 0..40 {
        let call = wait_call(c, p, vec![WaitFor::Prompt], 5000);
        match reply(c, call) {
            ControlMsg::PaneWaited {
                result: WaitResult::Prompt,
                ..
            } => {
                // The command-line mark comes right after the prompt's.
                std::thread::sleep(Duration::from_millis(50));
                return;
            }
            ControlMsg::CallError {
                name: Refusal::NoIntegration | Refusal::Limited,
                ..
            } => std::thread::sleep(Duration::from_millis(110)),
            other => panic!("{other:?}"),
        }
    }
    panic!("the daemon never took the prompt")
}

/// Types `command` with a run once the daemon has taken the prompt. A
/// refusal of the prompt types nothing, so trying again is safe.
fn run_when_ready(
    td: &TestDaemon,
    c: &TestConn,
    p: PaneId,
    command: &str,
    timeout_ms: u32,
    max_output: u32,
) -> u32 {
    let before = td.scripts().written(p).len();
    for _ in 0..10 {
        let call = run_call(c, p, command, timeout_ms, max_output);
        // Typed: the run waits for the shell now.
        let typed = || td.scripts().written(p).len() > before;
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline && !typed() {
            std::thread::sleep(Duration::from_millis(10));
        }
        if typed() {
            return call;
        }
        match refused(reply(c, call)) {
            Refusal::NotAtPrompt | Refusal::LineNotEmpty | Refusal::NoIntegration => {
                std::thread::sleep(Duration::from_millis(50));
            }
            other => panic!("refused: {other:?}"),
        }
    }
    panic!("the run was never typed")
}

struct Ran {
    record: u64,
    finished: bool,
    still_running: bool,
    end: Option<CommandState>,
    exit_code: Option<i32>,
    confirmed: bool,
    matched: bool,
    output: String,
    truncated: bool,
    partial: Option<OutputPartial>,
}

fn ran(m: ControlMsg) -> Ran {
    match m {
        ControlMsg::PaneRan {
            record,
            finished,
            still_running,
            end,
            exit_code,
            confirmed,
            matched,
            output,
            output_truncated,
            output_partial,
            ..
        } => Ran {
            record,
            finished,
            still_running,
            end,
            exit_code,
            confirmed,
            matched,
            output,
            truncated: output_truncated,
            partial: output_partial,
        },
        other => panic!("not a run's answer: {other:?}"),
    }
}

/// The shell takes the typed line `echo`, prints `output` and ends with
/// `code`, then shows the next prompt.
pub(super) fn shell_runs(td: &TestDaemon, p: PaneId, line: &str, output: &str, code: i32) {
    out(
        td,
        p,
        &format!("{line}\r\n{C}{output}\x1b]133;D;{code}\x07{A}$ {B}"),
    );
}

const READS_AND_WRITE: u8 = Rights::READS | Rights::WRITE;

// ---------------------------------------------------------------- reads

#[test]
fn a_reader_follows_ten_thousand_lines_without_losing_or_repeating_one() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let mut cursor = Some(read_now(&c, p, None).cursor);
    let mut got = Vec::new();
    for chunk in 0..10 {
        let text: String = (0..1000)
            .map(|i| format!("line {}\r\n", chunk * 1000 + i))
            .collect();
        out(&td, p, &text);
        shown(&td, p, &format!("line {}", chunk * 1000 + 999));
        loop {
            let r = read_now(&c, p, cursor);
            assert_eq!(r.gap, None);
            cursor = Some(r.cursor);
            if r.rows.is_empty() {
                break;
            }
            got.extend(r.rows);
        }
    }
    let want: Vec<String> = (0..10_000).map(|i| format!("line {i}")).collect();
    assert_eq!(got.len(), want.len());
    assert!(got == want, "a row lost or repeated");
}

#[test]
fn a_waiting_read_answers_at_the_first_new_row_or_when_its_time_is_up() {
    let (td, log) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    out(&td, p, "first\r\npartial");
    shown(&td, p, "partial");
    let r = read_now(&c, p, None);
    assert_eq!(r.rows.last().map(String::as_str), Some("first"));
    assert_eq!(r.tail.as_deref(), Some("partial"));
    // Nothing new: the wait runs out.
    let r2 = rows_of(reply(&c, read_call(&c, p, Some(r.cursor), 300)));
    assert!(r2.timed_out && r2.rows.is_empty());
    assert_eq!(r2.tail.as_deref(), Some("partial"));
    // A new row ends the wait.
    let call = read_call(&c, p, Some(r.cursor), 10_000);
    std::thread::sleep(Duration::from_millis(150));
    out(&td, p, " done\r\nnext");
    let r3 = rows_of(reply(&c, call));
    assert_eq!(r3.rows, ["partial done"]);
    assert!(!r3.timed_out);
    // A changed unfinished row ends a wait too, once output is quiet.
    let call = read_call(&c, p, Some(r3.cursor), 10_000);
    std::thread::sleep(Duration::from_millis(150));
    out(&td, p, " more");
    let r4 = rows_of(reply(&c, call));
    assert!(r4.rows.is_empty());
    assert_eq!(r4.tail.as_deref(), Some("next more"));
    // Reads count as reads in the log.
    eventually("a read in the log", || {
        !log.of(AccessAction::ControlCapture).is_empty()
    });
}

#[test]
fn a_reader_goes_on_across_a_change_of_size() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    out(&td, p, "before\r\n");
    shown(&td, p, "before");
    let r = read_now(&c, p, None);
    assert_eq!(r.rows.last().map(String::as_str), Some("before"));
    let h = td.handle().panes().get(p).unwrap();
    assert!(h.resize(100, 30, (0, 0)));
    out(&td, p, "after\r\n");
    shown(&td, p, "after");
    let r2 = read_now(&c, p, Some(r.cursor));
    assert_eq!(r2.gap, None);
    assert_eq!(r2.rows, ["after"]);
    assert_ne!(r2.cursor.epoch, r.cursor.epoch);
}

#[test]
fn a_reader_behind_cleared_history_and_after_the_alternate_screen() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let text: String = (0..100).map(|i| format!("old {i}\r\n")).collect();
    out(&td, p, &text);
    shown(&td, p, "old 99");
    // A reader that read one row of the history.
    c.send(ControlMsg::PaneRead {
        call: 900_001,
        pane: p,
        cursor: None,
        start: ReadStart::Oldest,
        max_rows: 1,
        max_bytes: 0,
        wait_ms: 0,
    });
    let first = rows_of(reply(&c, 900_001));
    assert_eq!(first.rows, ["old 0"]);
    // The program clears the scrollback.
    out(&td, p, "\x1b[3Jcleared\r\n");
    shown(&td, p, "cleared");
    let r = read_now(&c, p, Some(first.cursor));
    assert!(
        matches!(r.gap, Some(Gap::Evicted { skipped }) if skipped > 0),
        "{:?}",
        r.gap
    );
    assert_eq!(r.rows.last().map(String::as_str), Some("cleared"));
    // A full-screen program: nothing is finished while it shows.
    out(&td, p, "\x1b[?1049hfull\r\nscreen\r\n");
    shown(&td, p, "screen");
    let alt = read_now(&c, p, Some(r.cursor));
    assert!(alt.alt_screen && alt.rows.is_empty());
    // A wait ends when the main screen is back.
    let call = read_call(&c, p, Some(r.cursor), 10_000);
    std::thread::sleep(Duration::from_millis(150));
    out(&td, p, "\x1b[?1049lback\r\n");
    let back = rows_of(reply(&c, call));
    assert!(!back.alt_screen);
    let rest = read_now(&c, p, Some(r.cursor));
    assert!(rest.rows.iter().any(|t| t == "back"), "{:?}", rest.rows);
}

#[test]
fn a_reader_without_history_starts_at_the_screen_it_first_saw() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let text: String = (0..60).map(|i| format!("secret {i}\r\n")).collect();
    out(&td, p, &text);
    shown(&td, p, "secret 59");
    let (c, _) = open(&td, "work", Rights::READ_SCREEN).unwrap();
    let r = read_now(&c, p, None);
    assert!(!r.rows.iter().any(|t| t == "secret 0"), "{:?}", r.rows);
    // A made-up cursor at the oldest row reads nothing from before.
    let forged = ReadCursor { row: 0, ..r.cursor };
    let f = read_now(&c, p, Some(forged));
    assert!(matches!(f.gap, Some(Gap::Evicted { .. })));
    assert!(!f.rows.iter().any(|t| t == "secret 0"));
}

// ---------------------------------------------------------------- waits

#[test]
fn each_condition_of_a_wait_and_several_at_once() {
    let (td, _) = daemon_with(true, "shell.on_exit = \"hold\"\n");
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", READS_AND_WRITE).unwrap();
    // Without marks, a prompt cannot be waited for.
    let call = wait_call(&c, p, vec![WaitFor::Prompt], 1000);
    assert_eq!(refused(reply(&c, call)), Refusal::NoIntegration);
    shell(&td, &c, p);
    // At a prompt already: met at once.
    let call = wait_call(&c, p, vec![WaitFor::Prompt], 0);
    assert_eq!(waited(reply(&c, call)), (Some(0), WaitResult::Prompt));
    // The next command that ends.
    let call = wait_call(&c, p, vec![WaitFor::CommandEnded { after: None }], 10_000);
    std::thread::sleep(Duration::from_millis(100));
    shell_runs(&td, p, "make", "built\r\n", 2);
    let (met, result) = waited(reply(&c, call));
    assert_eq!(met, Some(0));
    let WaitResult::CommandEnded(rec) = result else {
        panic!("{result:?}");
    };
    assert_eq!(
        (rec.state, rec.exit_code),
        (CommandState::Finished, Some(2))
    );
    assert_eq!(rec.command.as_deref(), Some("make"));
    // A record closed after a given id: met at once.
    let call = wait_call(
        &c,
        p,
        vec![WaitFor::CommandEnded {
            after: Some(rec.id - 1),
        }],
        0,
    );
    assert!(matches!(waited(reply(&c, call)).1, WaitResult::CommandEnded(r) if r.id == rec.id));
    // Text written after the call, and text on the screen.
    let call = wait_call(
        &c,
        p,
        vec![WaitFor::Text {
            text: "built".into(),
            scope: TextScope::New,
        }],
        300,
    );
    assert_eq!(waited(reply(&c, call)), (None, WaitResult::TimedOut));
    let call = wait_call(
        &c,
        p,
        vec![
            WaitFor::Exit,
            WaitFor::Text {
                text: "ready to go".into(),
                scope: TextScope::New,
            },
        ],
        10_000,
    );
    std::thread::sleep(Duration::from_millis(100));
    out(&td, p, "ready to");
    out(&td, p, " go\r\n");
    let (met, result) = waited(reply(&c, call));
    assert_eq!(met, Some(1));
    let WaitResult::Text { row } = result else {
        panic!("{result:?}")
    };
    let h = td.handle().panes().get(p).unwrap();
    assert!(
        h.pane()
            .lock()
            .primary_grid()
            .row_by_id(RowId(row))
            .is_some_and(|r| r.text().contains("ready to go"))
    );
    let call = wait_call(
        &c,
        p,
        vec![WaitFor::Text {
            text: "built".into(),
            scope: TextScope::Screen,
        }],
        0,
    );
    assert!(matches!(waited(reply(&c, call)).1, WaitResult::Text { .. }));
    // (The rate of reads: ten a second.)
    std::thread::sleep(Duration::from_millis(1100));
    // Silence: counted from the call at the earliest.
    let start = std::time::Instant::now();
    let call = wait_call(&c, p, vec![WaitFor::Silence { ms: 300 }], 10_000);
    let (_, result) = waited(reply(&c, call));
    assert!(matches!(result, WaitResult::Silence { quiet_ms } if quiet_ms >= 300));
    assert!(start.elapsed() >= Duration::from_millis(300));
    // The end of the program.
    let call = wait_call(
        &c,
        p,
        vec![WaitFor::Silence { ms: 60_000 }, WaitFor::Exit],
        10_000,
    );
    std::thread::sleep(Duration::from_millis(100));
    td.scripts().exit(p, 3);
    assert_eq!(
        waited(reply(&c, call)),
        (Some(1), WaitResult::Exit { code: Some(3) })
    );
    // Met at once now.
    let call = wait_call(&c, p, vec![WaitFor::Exit], 0);
    assert_eq!(
        waited(reply(&c, call)),
        (Some(0), WaitResult::Exit { code: Some(3) })
    );
    // Any other condition is refused on an ended program.
    let call = wait_call(&c, p, vec![WaitFor::Silence { ms: 250 }], 0);
    assert_eq!(refused(reply(&c, call)), Refusal::PaneExited);
}

#[test]
fn what_a_wait_asks_is_checked_and_its_table_has_limits() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let cases = [
        (Vec::new(), Refusal::Invalid),
        (vec![WaitFor::Exit; 5], Refusal::Invalid),
        (
            vec![WaitFor::Text {
                text: String::new(),
                scope: TextScope::New,
            }],
            Refusal::Invalid,
        ),
        (
            vec![WaitFor::Text {
                text: "x".repeat(257),
                scope: TextScope::Screen,
            }],
            Refusal::TooLarge,
        ),
        (vec![WaitFor::Silence { ms: 249 }], Refusal::Invalid),
        (vec![WaitFor::Silence { ms: 600_001 }], Refusal::Invalid),
    ];
    for (until, want) in cases {
        let call = wait_call(&c, p, until, 0);
        assert_eq!(refused(reply(&c, call)), want);
    }
    // Eight waits fit; the ninth is one too many.
    let mut waiting = Vec::new();
    for _ in 0..8 {
        waiting.push(wait_call(&c, p, vec![WaitFor::Exit], 60_000));
    }
    // (The rate of reads: ten a second.)
    std::thread::sleep(Duration::from_millis(1100));
    let ninth = wait_call(&c, p, vec![WaitFor::Exit], 60_000);
    assert_eq!(refused(reply(&c, ninth)), Refusal::Limit);
    // A number still waiting is refused for any call.
    c.send(ControlMsg::PaneCapture {
        call: waiting[0],
        pane: p,
        what: CaptureWhat::Screen,
        max_rows: 0,
        max_bytes: 0,
    });
    let m = c.expect(
        "the refusal",
        |m| matches!(m, ControlMsg::CallError { call, .. } if *call == waiting[0]),
    );
    assert_eq!(refused(m), Refusal::Invalid);
    // A cancel ends a wait; a second cancel of it, and one of a call that
    // never was, are ignored.
    c.send(ControlMsg::CallCancel { call: waiting[0] });
    assert_eq!(refused(reply(&c, waiting[0])), Refusal::Cancelled);
    c.send(ControlMsg::CallCancel { call: waiting[0] });
    c.send(ControlMsg::CallCancel { call: 4_000_000 });
    assert!(
        c.drain(QUIET).iter().all(|e| !matches!(
            e,
            TestEvent::Msg(Message::Control(ControlMsg::CallError { .. }))
        )),
        "a cancel of nothing waiting was answered"
    );
    // The freed place takes a wait again.
    let call = wait_call(&c, p, vec![WaitFor::Exit], 60_000);
    assert!(c.drain(QUIET).is_empty(), "{call}");
}

#[test]
fn the_seventeenth_call_answers_limit() {
    let (td, _) = daemon(true);
    let owner = td.connect();
    let (_, first) = session(&owner, "work");
    // Eight panes, one run waiting in each: a pane takes one run at a
    // time.
    let mut panes = vec![first];
    for id in 0..7u64 {
        let before = td.scripts().started().len();
        owner.send(ControlMsg::Intent {
            id: 100 + id,
            rev: 0,
            intent: crabitty_session_proto::intent::Intent::NewTab(Launch::default()),
        });
        eventually("a new pane", || td.scripts().started().len() > before);
        panes.push(*td.scripts().started().last().unwrap());
    }
    let (c, _) = open(&td, "work", ALL).unwrap();
    for (i, q) in panes.iter().enumerate() {
        if i == 5 {
            std::thread::sleep(Duration::from_millis(1100));
        }
        shell(&td, &c, *q);
        let _ = run_when_ready(&td, &c, *q, "sleep 100", 600_000, 0);
        // The shell reports the start at once: a run still waiting for it
        // would end after the start wait (five seconds), which a slow
        // machine reaches before the seventeenth call, and free a place.
        out(&td, *q, &format!("sleep 100\r\n{C}"));
    }
    std::thread::sleep(Duration::from_millis(1100));
    // Eight waits: sixteen calls wait now.
    for _ in 0..8 {
        let _ = wait_call(&c, first, vec![WaitFor::Exit], 600_000);
    }
    assert!(c.drain(QUIET).iter().all(|e| !matches!(
        e,
        TestEvent::Msg(Message::Control(ControlMsg::CallError { .. }))
    )));
    // The seventeenth.
    let call = run_call(&c, first, "ls", 0, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::Limit);
    std::thread::sleep(Duration::from_millis(1100));
    let call = read_call(&c, first, None, 1000);
    assert_eq!(refused(reply(&c, call)), Refusal::Limit);
    // A read that does not wait needs no place.
    let _ = read_now(&c, first, None);
}

#[test]
fn a_wait_ends_when_its_program_ends() {
    // The pane's program ends.
    let (td, _) = daemon_with(true, "shell.on_exit = \"hold\"\n");
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let call = wait_call(&c, p, vec![WaitFor::Silence { ms: 60_000 }], 60_000);
    let read = read_call(&c, p, Some(read_now(&c, p, None).cursor), 60_000);
    std::thread::sleep(Duration::from_millis(100));
    out(&td, p, "last words");
    td.scripts().exit(p, 0);
    // Both answer; in whichever order.
    let (mut wait, mut rows) = (None, None);
    for _ in 0..2 {
        let m = c.expect("the answers", |m| {
            matches!(m,
                ControlMsg::PaneRows { call: n, .. }
                | ControlMsg::CallError { call: n, .. } if *n == call || *n == read)
        });
        match m {
            ControlMsg::PaneRows { .. } => rows = Some(rows_of(m)),
            m => wait = Some(refused(m)),
        }
    }
    assert_eq!(wait, Some(Refusal::PaneExited));
    // The read may have answered with the last words before the end was
    // seen. The wait's answer came after it, so the next read says so.
    let rows = rows.expect("the read's answer");
    assert!(rows.exited || read_now(&c, p, Some(rows.cursor)).exited);
}

#[test]
fn a_wait_ends_when_its_pane_is_closed() {
    // The pane goes (it is closed).
    let (td, _) = daemon(true);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    owner.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::Split {
            pane: p,
            axis: crabitty_session_proto::intent::Axis::Horizontal,
            launch: Launch::default(),
        },
    });
    eventually("a second pane", || td.scripts().started().len() >= 2);
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let call = wait_call(&c, p, vec![WaitFor::Silence { ms: 60_000 }], 60_000);
    std::thread::sleep(Duration::from_millis(100));
    owner.send(ControlMsg::Intent {
        id: 2,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::ClosePane {
            pane: p,
            confirmed: true,
        },
    });
    assert_eq!(refused(reply(&c, call)), Refusal::NotFound);
}

#[test]
fn a_wait_ends_with_its_session() {
    // The session ends.
    let (td, _) = daemon(true);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let call = wait_call(&c, p, vec![WaitFor::Exit], 60_000);
    std::thread::sleep(Duration::from_millis(100));
    owner.send(ControlMsg::KillSession {
        target: SessionTarget::Name("work".into()),
    });
    assert_eq!(refused(reply(&c, call)), Refusal::NotFound);
}

#[test]
fn a_wait_ends_when_the_calls_are_turned_off() {
    // The control calls are turned off.
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let call = wait_call(&c, p, vec![WaitFor::Exit], 60_000);
    std::thread::sleep(Duration::from_millis(100));
    td.handle().post(ActorMsg::ControlSettings(ControlSettings {
        enabled: false,
        ..ControlSettings::default()
    }));
    assert_eq!(refused(reply(&c, call)), Refusal::Forbidden);
    assert!(c.closed_within(Duration::from_secs(5)));
}

#[test]
fn a_run_left_by_its_connection_frees_its_pane() {
    // The connection goes while its run waits: nothing to answer, the
    // line stays typed, and the pane is free for the next run.
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    shell(&td, &c, p);
    let before = td.scripts().written(p).len();
    let _ = run_when_ready(&td, &c, p, "ls", 60_000, 0);
    let _ = wait_call(&c, p, vec![WaitFor::Exit], 60_000);
    c.close();
    let (c2, _) = open(&td, "work", ALL).unwrap();
    let call = run_when_ready(&td, &c2, p, "pwd", 60_000, 0);
    assert_eq!(&td.scripts().written(p)[before..], b"ls\rpwd\r");
    shell_runs(&td, p, "pwd", "/", 0);
    assert!(ran(reply(&c2, call)).finished);
}

#[test]
fn a_wait_ends_when_the_daemon_stops() {
    // The daemon stops.
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let call = wait_call(&c, p, vec![WaitFor::Exit], 60_000);
    std::thread::sleep(Duration::from_millis(100));
    let _ = td.stop();
    assert_eq!(refused(reply(&c, call)), Refusal::Failed);
}

// ----------------------------------------------------------------- runs

#[test]
fn a_run_types_the_line_and_answers_with_the_exit_code_and_output() {
    let (td, log) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    shell(&td, &c, p);
    let before = td.scripts().written(p).len();
    let call = run_when_ready(&td, &c, p, "true", 10_000, u32::MAX);
    // Exactly the line and one carriage return, once.
    assert_eq!(&written(&td, p, before + 5)[before..], b"true\r");
    shell_runs(&td, p, "true", "", 0);
    let r = ran(reply(&c, call));
    assert!(r.finished && !r.still_running);
    assert_eq!(
        (r.end, r.exit_code),
        (Some(CommandState::Finished), Some(0))
    );
    assert!(r.matched);
    // No jobs secret: the end rests on marks alone.
    assert!(!r.confirmed);
    // The log has the run before the bytes reached the pane.
    let runs = log.of(AccessAction::ControlRun);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].1, Some(before));
    let more = runs[0].0.control.as_ref().unwrap();
    assert_eq!(
        more.sha256.as_deref(),
        Some(&*crate::control::sha256_hex(b"true\r"))
    );
    // `false`, with output.
    let call = run_when_ready(&td, &c, p, "false", 10_000, u32::MAX);
    shell_runs(&td, p, "false", "one\r\ntwo\r\n", 1);
    let r = ran(reply(&c, call));
    assert!(r.finished);
    assert_eq!(r.exit_code, Some(1));
    assert_eq!(r.output, "one\ntwo");
    assert!(r.record > 0);
    // Output over the limit keeps its end.
    let call = run_when_ready(&td, &c, p, "seq", 10_000, 8);
    let lines: String = (0..50).map(|i| format!("n{i}\r\n")).collect();
    shell_runs(&td, p, "seq", &lines, 0);
    let r = ran(reply(&c, call));
    assert!(r.truncated);
    assert!(
        r.output.len() <= 8 && r.output.ends_with("n48\nn49"),
        "{:?}",
        r.output
    );
    // Something else on the line: not matched.
    let call = run_when_ready(&td, &c, p, "ls", 10_000, 0);
    shell_runs(&td, p, "lsx", "", 0);
    assert!(!ran(reply(&c, call)).matched);
}

#[test]
fn a_run_is_refused_where_it_cannot_type_safely() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    let before = td.scripts().written(p).len();
    // No marks at all.
    let call = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::NoIntegration);
    // Prompt marks only: the shell never says when a command starts.
    prompt(&td, p);
    std::thread::sleep(Duration::from_millis(200));
    let call = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::NoIntegration);
    shell(&td, &c, p);
    // Text on the line.
    out(&td, p, "partly typed");
    shown(&td, p, "partly typed");
    let call = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::LineNotEmpty);
    // A command runs: not at a prompt.
    out(&td, p, &format!("\r\n{C}"));
    std::thread::sleep(Duration::from_millis(200));
    let call = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::NotAtPrompt);
    // A full-screen program is open.
    out(&td, p, &format!("{D0}{A}$ {B}"));
    at_prompt(&c, p);
    out(&td, p, "\x1b[?1049h");
    eventually("the full-screen program", || {
        td.handle()
            .panes()
            .get(p)
            .is_some_and(|h| h.pane().lock().active_screen() == crabitty_vt_core::Screen::Alternate)
    });
    std::thread::sleep(Duration::from_millis(200));
    let call = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::AltScreen);
    // A line that is not one line.
    let call = run_call(&c, p, "ls\nrm -rf x", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::Invalid);
    // A tab without bracketed paste.
    out(&td, p, "\x1b[?1049l");
    std::thread::sleep(Duration::from_millis(200));
    let call = run_call(&c, p, "a\tb", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::Invalid);
    // Nothing was typed by any of these.
    assert_eq!(td.scripts().written(p).len(), before);
    // A second run on a pane with one in progress.
    let first = run_when_ready(&td, &c, p, "sleep 9", 60_000, 0);
    let second = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, second)), Refusal::Busy);
    let _ = first;
}

#[test]
fn a_run_without_the_right_to_write_and_a_read_only_peer_are_forbidden() {
    let (td, log) = daemon(false);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    shell(&td, &c, p);
    let before = td.scripts().written(p).len();
    let call = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::Forbidden);
    assert_eq!(td.scripts().written(p).len(), before);
    assert!(log.of(AccessAction::ControlRun).is_empty());
    let ro = td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadOnly);
    let _ = open_with(&ro, "work", ALL, "").unwrap();
    let call = run_call(&ro, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&ro, call)), Refusal::Forbidden);
    // Reads and waits work for it.
    let _ = read_now(&ro, p, None);
    let call = wait_call(&ro, p, vec![WaitFor::Prompt], 0);
    assert!(matches!(reply(&ro, call), ControlMsg::PaneWaited { .. }));
}

#[test]
fn a_run_that_does_not_end_or_does_not_start_in_time() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    shell(&td, &c, p);
    // It starts and never ends: still running when the time is up; the
    // command is not stopped.
    let call = run_when_ready(&td, &c, p, "sleep 999", 300, u32::MAX);
    let before = td.scripts().written(p).len();
    out(&td, p, &format!("sleep 999\r\n{C}"));
    let r = ran(reply(&c, call));
    assert!(r.still_running && !r.finished);
    assert_eq!(r.end, None);
    assert!(r.output.is_empty());
    assert!(!td.scripts().terminated(p));
    assert_eq!(td.scripts().written(p).len(), before);
    // A wait picks it up when it ends.
    let call = wait_call(
        &c,
        p,
        vec![WaitFor::CommandEnded {
            after: Some(r.record - 1),
        }],
        10_000,
    );
    std::thread::sleep(Duration::from_millis(100));
    out(&td, p, &format!("{D0}{A}$ {B}"));
    assert!(
        matches!(waited(reply(&c, call)).1, WaitResult::CommandEnded(rec) if rec.id == r.record)
    );
    // Typed, and the shell never says it started.
    let call = run_when_ready(&td, &c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::NotStarted);
}

#[test]
fn a_run_whose_pane_ends_or_closes_while_it_waits() {
    let (td, _) = daemon_with(true, "shell.on_exit = \"hold\"\n");
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    shell(&td, &c, p);
    let call = run_when_ready(&td, &c, p, "make", 60_000, u32::MAX);
    out(&td, p, &format!("make\r\n{C}half of it\r\n"));
    shown(&td, p, "half of it");
    std::thread::sleep(Duration::from_millis(100));
    td.scripts().exit(p, 1);
    let r = ran(reply(&c, call));
    assert!(!r.finished);
    assert_eq!(r.end, Some(CommandState::PaneExited));
    assert_eq!(r.exit_code, None);
    assert!(r.output.contains("half of it"), "{:?}", r.output);
    // A pane closed while its line was typed and not started.
    let (td, _) = daemon(true);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    owner.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::Split {
            pane: p,
            axis: crabitty_session_proto::intent::Axis::Horizontal,
            launch: Launch::default(),
        },
    });
    eventually("a second pane", || td.scripts().started().len() >= 2);
    let (c, _) = open(&td, "work", ALL).unwrap();
    shell(&td, &c, p);
    let call = run_when_ready(&td, &c, p, "ls", 60_000, 0);
    owner.send(ControlMsg::Intent {
        id: 2,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::ClosePane {
            pane: p,
            confirmed: true,
        },
    });
    let n = refused(reply(&c, call));
    assert!(
        matches!(n, Refusal::NotFound | Refusal::PaneExited),
        "{n:?}"
    );
}

#[test]
fn a_run_into_a_full_screen_program_says_its_output_is_partial() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    shell(&td, &c, p);
    let call = run_when_ready(&td, &c, p, "vi", 10_000, u32::MAX);
    out(
        &td,
        p,
        &format!("vi\r\n{C}\x1b[?1049hediting\r\n\x1b[?1049l{D0}{A}$ {B}"),
    );
    let r = ran(reply(&c, call));
    assert!(r.finished);
    assert_eq!(r.partial, Some(OutputPartial::AltScreen));
    assert!(!r.output.contains("editing"));
}

#[test]
fn a_run_in_a_pane_with_a_jobs_secret_types_only_at_a_confirmed_prompt() {
    let (td, _) = daemon(true);
    td.scripts().jobs_next_spawn();
    let (_, p) = detached(&td, "work");
    let report = td.scripts().jobs_report(p).expect("a secret");
    let (c, _) = open(&td, "work", ALL).unwrap();
    // A prompt with no report after the last command: forged marks look
    // like this.
    shell(&td, &c, p);
    let call = run_call(&c, p, "ls", 1000, 0);
    assert_eq!(refused(reply(&c, call)), Refusal::NotAtPrompt);
    // The shell's report, then the prompt.
    out(&td, p, &format!("{report}{A}$ {B}"));
    let call = run_when_ready(&td, &c, p, "ls", 10_000, u32::MAX);
    out(&td, p, &format!("ls\r\n{C}a b c\r\n{D0}{report}{A}$ {B}"));
    let r = ran(reply(&c, call));
    assert!(r.finished && r.confirmed, "confirmed");
    assert_eq!(r.output, "a b c");
    // An end mark inside the output, then the real one: not confirmed.
    let call = run_when_ready(&td, &c, p, "cat f", 10_000, 0);
    out(&td, p, &format!("cat f\r\n{C}{D0}{D0}{report}{A}$ {B}"));
    assert!(!ran(reply(&c, call)).confirmed);
}

// ------------------------------------------------------------ elsewhere

#[test]
fn the_waiting_calls_never_reach_another_session() {
    let (td, _) = daemon(true);
    let (_, mine) = detached(&td, "mine");
    let (_, theirs) = detached(&td, "theirs");
    let (c, _) = open(&td, "mine", ALL).unwrap();
    let none = PaneId(9_999_999);
    for pane in [theirs, none] {
        let r = refused(reply(&c, read_call(&c, pane, None, 0)));
        assert_eq!(r, Refusal::NotFound);
        let w = refused(reply(&c, wait_call(&c, pane, vec![WaitFor::Exit], 0)));
        assert_eq!(w, Refusal::NotFound);
        let x = refused(reply(&c, run_call(&c, pane, "ls", 0, 0)));
        assert_eq!(x, Refusal::NotFound);
    }
    assert!(td.scripts().written(theirs).is_empty());
    let _ = read_now(&c, mine, None);
}
