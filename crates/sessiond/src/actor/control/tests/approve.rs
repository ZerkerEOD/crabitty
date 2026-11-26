//! A write that a person has to allow, through the daemon: who is asked,
//! what the prompt holds, every way a request ends, the order of writes,
//! the pause after denials, and the log. The owner's connection plays the
//! client that shows the prompt.

use crabitty_session_proto::control::{ApprovalChoice, ApprovalEnd, ApprovalKind};

use super::*;

/// A prompt as the owner received it.
#[derive(Debug)]
struct Asked {
    id: u64,
    bytes: Vec<u8>,
    sha256: [u8; 32],
    kind: ApprovalKind,
    may_grant: bool,
    label: String,
    pane: Option<PaneId>,
}

fn asked(c: &TestConn) -> Asked {
    match c.expect("a prompt", |m| {
        matches!(m, ControlMsg::ApprovalRequest { .. })
    }) {
        ControlMsg::ApprovalRequest {
            id,
            bytes,
            sha256,
            kind,
            may_grant,
            label,
            pane,
            ..
        } => Asked {
            id,
            bytes,
            sha256,
            kind,
            may_grant,
            label,
            pane,
        },
        _ => unreachable!(),
    }
}

fn closed(c: &TestConn, id: u64) -> ApprovalEnd {
    match c.expect(
        "the prompt closed",
        |m| matches!(m, ControlMsg::ApprovalClosed { id: n, .. } if *n == id),
    ) {
        ControlMsg::ApprovalClosed { why, .. } => why,
        _ => unreachable!(),
    }
}

fn no_prompt(c: &TestConn) {
    for e in c.drain(QUIET) {
        if let TestEvent::Msg(Message::Control(m @ ControlMsg::ApprovalRequest { .. })) = e {
            panic!("an unexpected prompt: {m:?}");
        }
    }
}

fn answer_with(c: &TestConn, id: u64, choice: ApprovalChoice) {
    c.send(ControlMsg::ApprovalAnswer { id, choice });
}

/// Sends a `PaneSend` without waiting: its number.
fn send_call(c: &TestConn, pane: PaneId, bytes: &[u8]) -> u32 {
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane,
        mode: SendMode::Raw,
        bytes: bytes.to_vec(),
    });
    call
}

fn sent(m: ControlMsg) -> Result<Approval, Refusal> {
    match m {
        ControlMsg::PaneSent { approval, .. } => Ok(approval),
        ControlMsg::CallError { name, .. } => Err(name),
        other => panic!("{other:?}"),
    }
}

/// A daemon, the owner attached to session "work" (a local, read-write
/// client that offered the control calls), and a control attachment on it
/// that holds `write_ask`.
fn setup() -> (TestDaemon, Arc<Log>, TestConn, TestConn, PaneId) {
    setup_waits(WAITS)
}

fn setup_waits(waits: TestWaits) -> (TestDaemon, Arc<Log>, TestConn, TestConn, PaneId) {
    let (td, log) = daemon_waits(false, "", waits);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let (c, r) = open_on(&td, "work", ALL);
    let (_, rights, _) = r.unwrap();
    assert!(rights.has(Rights::WRITE_ASK) && !rights.has(Rights::WRITE));
    (td, log, owner, c, p)
}

#[test]
fn allowed_once_the_shown_bytes_are_logged_then_written() {
    let (td, log, owner, c, p) = setup();
    let call = send_call(&c, p, b"make test\r");
    let a = asked(&owner);
    assert_eq!(a.bytes, b"make test\r");
    assert_eq!(a.sha256, crabitty_crypto::sha256(b"make test\r"));
    assert_eq!(
        a.kind,
        ApprovalKind::Send {
            mode: SendMode::Raw
        }
    );
    assert_eq!(a.label, "a test");
    assert_eq!(a.pane, Some(p));
    assert!(a.may_grant);
    // Nothing is written while the person decides.
    std::thread::sleep(Duration::from_millis(100));
    assert!(td.scripts().written(p).is_empty());
    answer_with(&owner, a.id, ApprovalChoice::Once);
    assert_eq!(closed(&owner, a.id), ApprovalEnd::Answered);
    assert_eq!(sent(answer(&c, call)), Ok(Approval::Once));
    assert_eq!(written(&td, p, 10), b"make test\r");
    // One record, taken before any byte reached the pane, with the hash
    // of exactly what was written and the client that allowed it.
    let sends = log.of(AccessAction::ControlSend);
    assert_eq!(sends.len(), 1);
    let (r, given) = &sends[0];
    assert_eq!(*given, Some(0));
    let more = r.control.as_ref().unwrap();
    assert_eq!(more.approval, Some("once"));
    assert!(more.approver.is_some());
    assert_eq!(
        more.sha256.as_deref(),
        Some(crate::control::sha256_hex(&td.scripts().written(p)).as_str())
    );
    // A second answer to the same prompt changes nothing.
    answer_with(&owner, a.id, ApprovalChoice::Once);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(td.scripts().written(p), b"make test\r");
}

#[test]
fn allowed_for_the_session_later_writes_to_that_pane_need_no_prompt() {
    let (td, log, owner, c, p) = setup();
    let call = send_call(&c, p, b"a");
    let a = asked(&owner);
    answer_with(&owner, a.id, ApprovalChoice::Session);
    assert_eq!(sent(answer(&c, call)), Ok(Approval::SessionGrant));
    let call = send_call(&c, p, b"b");
    assert_eq!(sent(answer(&c, call)), Ok(Approval::SessionGrant));
    no_prompt(&owner);
    assert_eq!(written(&td, p, 2), b"ab");
    let approvals: Vec<_> = log
        .of(AccessAction::ControlSend)
        .iter()
        .map(|(r, _)| r.control.as_ref().unwrap().approval)
        .collect();
    assert_eq!(approvals, [Some("session"), Some("session")]);
    // The clients see the grant in the list.
    eventually("the grant in the list", || {
        td.handle().panes().get(p).is_some()
    });
    let list = notice(&owner);
    assert_eq!(list.first().map(|i| i.session_grants), Some(1));
}

#[test]
fn turning_the_session_choice_off_ends_what_it_allowed() {
    let (td, _, owner, c, p) = setup();
    let call = send_call(&c, p, b"a");
    let a = asked(&owner);
    answer_with(&owner, a.id, ApprovalChoice::Session);
    assert_eq!(sent(answer(&c, call)), Ok(Approval::SessionGrant));
    // A second write waits at its prompt, which still offers the choice.
    let (c2, _) = open(&td, "work", ALL).unwrap();
    let call2 = send_call(&c2, p, b"b");
    let a2 = asked(&owner);
    assert!(a2.may_grant);
    td.handle().post(ActorMsg::ControlSettings(ControlSettings {
        session_grant: false,
        ..ControlSettings::default()
    }));
    // The first program is asked again.
    let call = send_call(&c, p, b"c");
    // The choice made on the prompt shown before allows that one write.
    answer_with(&owner, a2.id, ApprovalChoice::Session);
    assert_eq!(sent(answer(&c2, call2)), Ok(Approval::Once));
    let a3 = asked(&owner);
    assert_eq!(a3.bytes, b"c");
    assert!(!a3.may_grant);
    answer_with(&owner, a3.id, ApprovalChoice::Deny);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Denied));
    assert_eq!(written(&td, p, 2), b"ab");
    let call2 = send_call(&c2, p, b"d");
    let a4 = asked(&owner);
    assert_eq!(a4.bytes, b"d");
    answer_with(&owner, a4.id, ApprovalChoice::Deny);
    assert_eq!(sent(answer(&c2, call2)), Err(Refusal::Denied));
}

#[test]
fn the_session_choice_without_the_setting_is_a_denial() {
    let (td, log) = daemon_with(false, "sessiond.control.session_grant = false\n");
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    let call = send_call(&c, p, b"x");
    let a = asked(&owner);
    assert!(!a.may_grant);
    answer_with(&owner, a.id, ApprovalChoice::Session);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Denied));
    assert!(td.scripts().written(p).is_empty());
    assert!(log.of(AccessAction::ControlSend).is_empty());
}

#[test]
fn denied_nothing_is_written_and_the_refusal_is_logged() {
    let (td, log, owner, c, p) = setup();
    let call = send_call(&c, p, b"rm -rf ~\r");
    let a = asked(&owner);
    answer_with(&owner, a.id, ApprovalChoice::Deny);
    assert_eq!(closed(&owner, a.id), ApprovalEnd::Answered);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Denied));
    std::thread::sleep(Duration::from_millis(100));
    assert!(td.scripts().written(p).is_empty());
    let refused = log.of(AccessAction::ControlRefused);
    assert_eq!(refused.len(), 1);
    let (r, _) = &refused[0];
    assert_eq!(r.detail.as_deref(), Some("denied"));
    let more = r.control.as_ref().unwrap();
    assert_eq!(more.approval, Some("denied"));
    assert!(more.approver.is_some());
    assert_eq!(
        more.sha256.as_deref(),
        Some(crate::control::sha256_hex(b"rm -rf ~\r").as_str())
    );
}

#[test]
fn nobody_answers_in_time() {
    let (td, log, owner, c, p) = setup_waits(TestWaits {
        log: Duration::from_millis(300),
        approval: Duration::from_millis(300),
    });
    let call = send_call(&c, p, b"x");
    let a = asked(&owner);
    assert_eq!(closed(&owner, a.id), ApprovalEnd::TimedOut);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::ApprovalTimeout));
    // A late answer allows nothing.
    answer_with(&owner, a.id, ApprovalChoice::Once);
    std::thread::sleep(Duration::from_millis(100));
    assert!(td.scripts().written(p).is_empty());
    let refused = log.of(AccessAction::ControlRefused);
    assert_eq!(
        refused[0].0.control.as_ref().unwrap().approval,
        Some("timeout")
    );
}

#[test]
fn the_approver_detaches_and_the_next_client_is_not_asked() {
    let (td, _, owner, c, p) = setup();
    let other = td.connect();
    other.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    other.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }));
    // The owner is the most recently active one.
    let _ = owner.input(p, b"k");
    std::thread::sleep(Duration::from_millis(50));
    let call = send_call(&c, p, b"x");
    let _ = asked(&owner);
    owner.close();
    assert_eq!(sent(answer(&c, call)), Err(Refusal::NoApprover));
    no_prompt(&other);
    assert_eq!(td.scripts().written(p), b"k");
}

#[test]
fn an_answer_from_any_other_connection_is_ignored() {
    let (td, _, owner, c, p) = setup();
    let other = td.connect();
    other.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    other.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }));
    // The owner types last, so the owner is asked.
    let _ = owner.input(p, b"k");
    std::thread::sleep(Duration::from_millis(50));
    let call = send_call(&c, p, b"x");
    let a = asked(&owner);
    // Another client, the control connection itself, and a connection
    // attached nowhere answer: none of it counts, none of them is closed.
    answer_with(&other, a.id, ApprovalChoice::Once);
    answer_with(&c, a.id, ApprovalChoice::Once);
    let loose = td.connect();
    answer_with(&loose, a.id, ApprovalChoice::Once);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(td.scripts().written(p), b"k");
    assert!(!other.closed_within(Duration::from_millis(10)));
    assert!(!loose.closed_within(Duration::from_millis(10)));
    // The one asked still decides.
    answer_with(&owner, a.id, ApprovalChoice::Deny);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Denied));
}

#[test]
fn an_answer_from_a_client_that_became_read_only_is_ignored() {
    let (td, _, owner, c, p) = setup();
    let call = send_call(&c, p, b"x");
    let a = asked(&owner);
    td.handle()
        .post(ActorMsg::TestRole(owner.id, Role::ReadOnly));
    answer_with(&owner, a.id, ApprovalChoice::Once);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::NoApprover));
    assert_eq!(closed(&owner, a.id), ApprovalEnd::Ended);
    assert!(td.scripts().written(p).is_empty());
}

#[test]
fn a_guest_and_a_control_connection_are_never_asked() {
    let (td, _) = daemon(false);
    let owner = td.connect_as(
        ClientKind::Gui,
        features::OFFERED & !features::CONTROL,
        Role::ReadWrite,
    );
    let (_, p) = session(&owner, "work");
    let guest = td.connect_guest(ClientKind::Tui, Role::ReadWrite, &["work"]);
    guest.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    guest.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let (c, _) = open(&td, "work", ALL).unwrap();
    let (watcher, _) = open(&td, "work", Rights::READ_SCREEN).unwrap();
    let call = send_call(&c, p, b"x");
    assert_eq!(sent(answer(&c, call)), Err(Refusal::NoApprover));
    no_prompt(&guest);
    no_prompt(&watcher);
    // A guest's answer is refused as any request it may not make.
    answer_with(&guest, 1, ApprovalChoice::Once);
    guest.expect("the refusal", |m| {
        matches!(
            m,
            ControlMsg::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        )
    });
    assert!(td.scripts().written(p).is_empty());
}

#[test]
fn three_denials_pause_the_program() {
    let (_td, log, owner, c, p) = setup();
    for _ in 0..3 {
        let call = send_call(&c, p, b"x");
        let a = asked(&owner);
        answer_with(&owner, a.id, ApprovalChoice::Deny);
        assert_eq!(sent(answer(&c, call)), Err(Refusal::Denied));
    }
    let call = send_call(&c, p, b"x");
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Limited));
    no_prompt(&owner);
    let refused = log.of(AccessAction::ControlRefused);
    assert_eq!(refused.last().unwrap().0.detail.as_deref(), Some("limited"));
}

#[test]
fn a_second_write_waits_behind_the_first_and_follows_it() {
    let (td, _, owner, c, p) = setup();
    let first = send_call(&c, p, b"1");
    let second = send_call(&c, p, b"2");
    let a = asked(&owner);
    assert_eq!(a.bytes, b"1");
    // Only one prompt is open.
    no_prompt(&owner);
    answer_with(&owner, a.id, ApprovalChoice::Once);
    assert_eq!(sent(answer(&c, first)), Ok(Approval::Once));
    let b = asked(&owner);
    assert_eq!(b.bytes, b"2");
    answer_with(&owner, b.id, ApprovalChoice::Once);
    assert_eq!(sent(answer(&c, second)), Ok(Approval::Once));
    assert_eq!(written(&td, p, 2), b"12");
}

#[test]
fn one_prompt_and_four_waiting_per_session_beyond_that_limit() {
    let (td, _, owner, _c, p) = setup();
    let mut calls = Vec::new();
    for _ in 0..6 {
        let (c, _) = open(&td, "work", ALL).unwrap();
        let call = send_call(&c, p, b"x");
        calls.push((c, call));
    }
    let a = asked(&owner);
    let (last, call) = calls.last().unwrap();
    assert_eq!(sent(answer(last, *call)), Err(Refusal::Limit));
    answer_with(&owner, a.id, ApprovalChoice::Deny);
    // The next one is shown after it.
    let _ = asked(&owner);
}

#[test]
fn a_cancel_or_a_lost_caller_closes_the_prompt_and_writes_nothing() {
    let (td, log, owner, c, p) = setup();
    let call = send_call(&c, p, b"x");
    let a = asked(&owner);
    c.send(ControlMsg::CallCancel { call });
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Cancelled));
    assert_eq!(closed(&owner, a.id), ApprovalEnd::Cancelled);
    let _ = send_call(&c, p, b"y");
    let b = asked(&owner);
    c.close();
    assert_eq!(closed(&owner, b.id), ApprovalEnd::Cancelled);
    answer_with(&owner, b.id, ApprovalChoice::Once);
    std::thread::sleep(Duration::from_millis(100));
    assert!(td.scripts().written(p).is_empty());
    eventually("two cancels in the log", || {
        log.of(AccessAction::ControlRefused)
            .iter()
            .filter(|(r, _)| r.detail.as_deref() == Some("cancelled"))
            .count()
            == 2
    });
}

#[test]
fn the_end_of_the_pane_closes_the_prompt_before_the_refusal() {
    let (td, _, owner, c, p) = setup();
    let call = send_call(&c, p, b"x");
    let a = asked(&owner);
    td.scripts().exit(p, 0);
    assert_eq!(closed(&owner, a.id), ApprovalEnd::PaneGone);
    // The program ended; the pane may close with it (the last pane of the
    // session does).
    let r = sent(answer(&c, call));
    assert!(
        matches!(r, Err(Refusal::PaneExited | Refusal::NotFound)),
        "{r:?}"
    );
    assert!(td.scripts().written(p).is_empty());
}

#[test]
fn the_end_of_the_session_closes_the_prompt() {
    let (td, _, owner, c, p) = setup();
    let call = send_call(&c, p, b"x");
    let a = asked(&owner);
    owner.send(ControlMsg::KillSession {
        target: SessionTarget::Name("work".into()),
    });
    // Its panes go first.
    assert_eq!(closed(&owner, a.id), ApprovalEnd::PaneGone);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::NotFound));
    assert!(td.scripts().written(p).is_empty());
}

#[test]
fn a_full_log_fails_the_write_without_holding_the_daemon() {
    let (td, log) = daemon_waits(
        true,
        "",
        TestWaits {
            log: Duration::from_millis(800),
            approval: Duration::from_secs(3),
        },
    );
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    log.full.store(true, Ordering::Release);
    let call = send_call(&c, p, b"x");
    // While the write waits for the log, another connection is served.
    std::thread::sleep(Duration::from_millis(50));
    let other = td.connect();
    let asked_at = std::time::Instant::now();
    let _ = sessions(&other);
    assert!(
        asked_at.elapsed() < Duration::from_millis(500),
        "the daemon was held: {:?}",
        asked_at.elapsed()
    );
    assert!(c.recv_control(Duration::from_millis(10)).is_none());
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Failed));
    assert!(td.scripts().written(p).is_empty());
    // A record that the log took late still comes before the bytes.
    log.full.store(false, Ordering::Release);
    let call = send_call(&c, p, b"y");
    assert_eq!(sent(answer(&c, call)), Ok(Approval::NotNeeded));
    assert_eq!(written(&td, p, 1), b"y");
}

#[test]
fn a_paste_whose_record_waited_while_the_paste_mode_changed_is_not_written() {
    let (td, log) = daemon_waits(
        true,
        "",
        TestWaits {
            log: Duration::from_secs(5),
            approval: Duration::from_secs(3),
        },
    );
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    log.full.store(true, Ordering::Release);
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode: SendMode::Paste,
        bytes: b"echo hi".to_vec(),
    });
    // The record waits for the log; the program turns bracketed paste on.
    std::thread::sleep(Duration::from_millis(50));
    out(&td, p, "\x1b[?2004h");
    bracketed(&td, p, true);
    log.full.store(false, Ordering::Release);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Invalid));
    assert!(td.scripts().written(p).is_empty());
    // The log says both: the write, and that it did not happen.
    assert_eq!(log.of(AccessAction::ControlSend).len(), 1);
    assert_eq!(log.of(AccessAction::ControlRefused).len(), 1);
}

#[test]
fn a_run_allowed_after_the_line_changed_is_refused() {
    let (td, _, owner, c, p) = setup();
    // A shell that ran one command and waits at a fresh prompt.
    out(&td, p, &format!("{A}$ {B}\r\n{C}{D0}{A}$ {B}"));
    eventually("the prompt taken", || {
        let call = next_call();
        c.send(ControlMsg::PaneWait {
            call,
            pane: p,
            until: vec![crabitty_session_proto::control::WaitFor::Prompt],
            timeout_ms: 0,
        });
        matches!(
            c.expect("the wait", |m| matches!(m,
                ControlMsg::PaneWaited { call: n, .. }
                | ControlMsg::CallError { call: n, .. } if *n == call)),
            ControlMsg::PaneWaited {
                result: crabitty_session_proto::control::WaitResult::Prompt,
                ..
            }
        )
    });
    std::thread::sleep(Duration::from_millis(100));
    let call = next_call();
    c.send(ControlMsg::PaneRun {
        call,
        pane: p,
        command: "make".into(),
        timeout_ms: 1000,
        max_output: 0,
    });
    let a = asked(&owner);
    assert_eq!(a.kind, ApprovalKind::Run);
    assert_eq!(a.bytes, b"make\r");
    // The user types while the person decides.
    out(&td, p, "ls");
    shown(&td, p, "$ ls");
    answer_with(&owner, a.id, ApprovalChoice::Once);
    match answer_run(&c, call) {
        ControlMsg::CallError { name, .. } => assert_eq!(name, Refusal::LineNotEmpty),
        other => panic!("{other:?}"),
    }
    assert!(td.scripts().written(p).is_empty());
}

fn answer_run(c: &TestConn, call: u32) -> ControlMsg {
    c.expect("the answer to the run", |m| {
        matches!(m,
            ControlMsg::PaneRan { call: n, .. }
            | ControlMsg::CallError { call: n, .. } if *n == call)
    })
}

#[test]
fn a_paste_allowed_after_the_paste_mode_changed_is_refused() {
    let (td, _, owner, c, p) = setup();
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode: SendMode::Paste,
        bytes: b"echo hi".to_vec(),
    });
    let a = asked(&owner);
    assert_eq!(a.bytes, b"echo hi");
    out(&td, p, "\x1b[?2004h");
    bracketed(&td, p, true);
    answer_with(&owner, a.id, ApprovalChoice::Once);
    assert_eq!(sent(answer(&c, call)), Err(Refusal::Invalid));
    assert!(td.scripts().written(p).is_empty());
}
