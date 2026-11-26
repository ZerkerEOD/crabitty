//! A session window's approval prompt against a scripted link
//! (session-control 6.3): who is never asked, what reaches the pane while
//! it is open (nothing), the answer once on the link, and every other way
//! it ends.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_session_proto::control::{
    ApprovalChoice, ApprovalEnd, ApprovalKind, ControlTransport, SendMode,
};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use super::TerminalWindow;
use super::session_tests::{FakeLink, NoWake, TestHost, attached, info};
use crate::input::{KeyInput, MouseInput, MouseInputKind};
use crate::layout::PaneId;
use crate::session::approval::{Allow, Control, Fit, closed_line};
use crate::session::{
    ApprovalPrompt, ClientAnswer, ConnectionState, Role, SessionUpdate, ViewMode,
};
use crate::{InputEvent, Pane};

/// What a pane's program was given.
#[derive(Debug, Default)]
struct Typed(Mutex<Vec<u8>>);

impl crate::PaneSource for Typed {
    fn write(&self, b: Vec<u8>) {
        self.0.lock().unwrap().extend(b);
    }
    fn resize(&self, _: crate::WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
        crabitty_vt_core::config::EngineRole::Mirror
    }
    fn owns_geometry(&self) -> bool {
        false
    }
}

fn request(id: u64, pane: Option<PaneId>) -> ApprovalPrompt {
    ApprovalPrompt {
        id,
        control: 1,
        label: "helper".into(),
        pid: Some(4242),
        transport: ControlTransport::Local,
        token: None,
        pane,
        wire_pane: pane.map(|p| p.0),
        replay_of: None,
        kind: ApprovalKind::Send {
            mode: SendMode::Raw,
        },
        bytes: b"make test\r".to_vec(),
        may_grant: true,
        expires_ms: 0,
    }
}

/// A split session window whose focused pane `b` records what it is given.
fn window() -> (TerminalWindow, TestHost, FakeLink, PaneId, Arc<Typed>) {
    let (mut w, mut host, link, _a, b) = attached();
    let typed = Arc::new(Typed::default());
    let c = Config::default();
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24));
    let (mirror, _input) = Pane::from_source(
        crabitty_vt_core::Terminal::new(engine),
        typed.clone(),
        Arc::new(NoWake),
    );
    link.push(SessionUpdate::PaneAdded {
        pane: b,
        handle: Box::new(mirror),
    });
    w.on_wake(&mut host, Instant::now());
    (w, host, link, b, typed)
}

fn key(w: &mut TerminalWindow, host: &mut TestHost, key: Key, text: &str) {
    for kind in [KeyEventKind::Press, KeyEventKind::Release] {
        w.handle_input(
            host,
            InputEvent::Key(KeyInput {
                event: KeyEvent {
                    key,
                    kind,
                    mods: Modifiers::NONE,
                    shifted: None,
                    base_layout: None,
                    text: if kind == KeyEventKind::Press {
                        text.into()
                    } else {
                        String::new()
                    },
                },
                physical: None,
            }),
        );
    }
}

fn typed(t: &Typed) -> Vec<u8> {
    t.0.lock().unwrap().clone()
}

/// Opens prompt `id` for pane `pane` at `t0`; the shell's view shows
/// its whole text.
fn ask(w: &mut TerminalWindow, host: &mut TestHost, link: &FakeLink, id: u64, pane: PaneId) {
    link.push(SessionUpdate::Approval(request(id, Some(pane))));
    let t0 = Instant::now();
    w.on_wake(host, t0);
    w.approval_view(host, id, Fit::Whole, t0);
}

#[test]
fn a_request_is_shown_with_its_pane_marked() {
    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    assert_eq!(w.approval().map(|s| s.id()), Some(3));
    let m = host.approvals.last().expect("the shell draws the prompt");
    assert_eq!(m.id, 3);
    assert!(m.pane.contains("marked"));
    assert!(m.what.contains(&format!("pane {}", b.0)));
    assert!(link.answers().is_empty(), "nothing is answered by itself");
}

#[test]
fn a_guest_window_never_shows_one_and_never_answers() {
    let (mut w, mut host, link, b, _) = window();
    link.with(|s| s.guest_of = Some("dana".into()));
    ask(&mut w, &mut host, &link, 3, b);
    assert!(host.approvals.is_empty());
    assert!(w.approval().is_none());
    assert!(link.answers().is_empty());
}

#[test]
fn a_read_only_attachment_never_shows_one() {
    let (mut w, mut host, link, b, _) = window();
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    ask(&mut w, &mut host, &link, 3, b);
    assert!(host.approvals.is_empty());
    assert!(link.answers().is_empty());
}

#[test]
fn a_token_request_that_does_not_decode_is_shown_nowhere_and_not_answered() {
    let (mut w, mut host, link, _, _) = window();
    let mut r = request(4, None);
    r.kind = ApprovalKind::MintToken;
    link.push(SessionUpdate::Approval(r));
    w.on_wake(&mut host, Instant::now());
    assert!(host.approvals.is_empty());
    assert!(w.approval().is_none());
    assert!(link.answers().is_empty());
}

#[test]
fn a_shell_without_the_prompt_shows_nothing_and_answers_nothing() {
    let (mut w, mut host, link, b, _) = window();
    host.no_approval_ui = true;
    ask(&mut w, &mut host, &link, 3, b);
    assert!(w.approval().is_none());
    assert!(link.answers().is_empty());
}

#[test]
fn one_prompt_at_a_time() {
    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    link.push(SessionUpdate::Approval(request(4, Some(b))));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.approval().map(|s| s.id()), Some(3));
    assert!(host.approvals.iter().all(|m| m.id == 3));
}

#[test]
fn two_clicks_with_a_pause_allow_once_and_answer_once() {
    let (mut w, mut host, link, b, typed_) = window();
    ask(&mut w, &mut host, &link, 3, b);
    let t = Instant::now() + Duration::from_millis(600);
    w.approval_click(&mut host, 3, Control::Choose(Allow::Once), t);
    // The confirmation does nothing yet.
    w.approval_click(
        &mut host,
        3,
        Control::Confirm,
        t + Duration::from_millis(100),
    );
    assert!(link.answers().is_empty());
    assert!(host.approvals.last().unwrap().confirm.is_some());
    w.approval_click(
        &mut host,
        3,
        Control::Confirm,
        t + Duration::from_millis(500),
    );
    assert_eq!(
        link.answers(),
        vec![ClientAnswer::Approval {
            id: 3,
            choice: ApprovalChoice::Once
        }]
    );
    assert!(w.approval().is_none());
    assert_eq!(host.approvals_closed, 1);
    // Once: nothing more is sent, by click, by closing or by detaching.
    w.approval_click(
        &mut host,
        3,
        Control::Confirm,
        t + Duration::from_millis(900),
    );
    w.detach_session();
    assert_eq!(link.answers().len(), 1);
    // The window never writes the bytes itself.
    assert!(typed(&typed_).is_empty());
}

#[test]
fn keys_reach_the_prompt_and_never_the_pane() {
    let (mut w, mut host, link, b, typed_) = window();
    // The pane takes keys before.
    key(&mut w, &mut host, Key::Char('x'), "x");
    assert_eq!(typed(&typed_), b"x");
    ask(&mut w, &mut host, &link, 3, b);
    // Typing meant for the pane, in the first pause: it reaches nothing.
    for c in ['l', 's', 'a', 'y'] {
        key(&mut w, &mut host, Key::Char(c), &c.to_string());
    }
    key(&mut w, &mut host, Key::Named(NamedKey::Enter), "\r");
    assert_eq!(typed(&typed_), b"x");
    assert!(link.answers().is_empty(), "nothing in the pause answers");
    // A click on the terminal does not reach the pane either.
    w.handle_input(
        &mut host,
        InputEvent::Mouse(MouseInput {
            kind: MouseInputKind::Press(crabitty_vt_core::input::MouseButton::Middle),
            x: 600.0,
            y: 100.0,
            mods: Modifiers::NONE,
            clicks: 1,
        }),
    );
    std::thread::sleep(crate::session::approval::PAUSE + Duration::from_millis(20));
    key(&mut w, &mut host, Key::Named(NamedKey::Escape), "\x1b");
    assert_eq!(
        link.answers(),
        vec![ClientAnswer::Approval {
            id: 3,
            choice: ApprovalChoice::Deny
        }]
    );
    assert_eq!(typed(&typed_), b"x", "not even the release of Escape");
    // Closed: keys go to the pane again.
    key(&mut w, &mut host, Key::Char('z'), "z");
    assert_eq!(typed(&typed_), b"xz");
}

#[test]
fn enter_never_allows() {
    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    std::thread::sleep(crate::session::approval::PAUSE + Duration::from_millis(20));
    key(&mut w, &mut host, Key::Named(NamedKey::Enter), "\r");
    assert_eq!(
        link.answers(),
        vec![ClientAnswer::Approval {
            id: 3,
            choice: ApprovalChoice::Deny
        }]
    );
}

#[test]
fn a_paste_does_not_reach_the_pane_while_one_is_open() {
    let (mut w, mut host, link, b, typed_) = window();
    w.perform(&mut host, &ActionRef::parse("paste").unwrap())
        .unwrap();
    let (_, token) = *host.reads.last().expect("a clipboard read");
    ask(&mut w, &mut host, &link, 3, b);
    w.clipboard_text(token, Some("rm -rf ~\r".into()));
    assert!(typed(&typed_).is_empty());
}

#[test]
fn closed_by_the_daemon_it_goes_with_one_line() {
    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    link.push(SessionUpdate::ApprovalClosed {
        id: 3,
        why: Some(ApprovalEnd::TimedOut),
    });
    w.on_wake(&mut host, Instant::now());
    assert!(w.approval().is_none());
    assert_eq!(host.approvals_closed, 1);
    assert_eq!(w.toast(), Some(closed_line(Some(ApprovalEnd::TimedOut))));
    // A late click does nothing.
    w.approval_click(
        &mut host,
        3,
        Control::Deny,
        Instant::now() + Duration::from_secs(1),
    );
    assert!(link.answers().is_empty());
}

#[test]
fn a_lost_connection_or_a_detach_closes_it() {
    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    link.push(SessionUpdate::ApprovalClosed { id: 3, why: None });
    w.on_wake(&mut host, Instant::now());
    assert!(w.approval().is_none());
    assert_eq!(w.toast(), Some(closed_line(None)));

    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    link.push(SessionUpdate::Detached { by_other: true });
    w.on_wake(&mut host, Instant::now());
    assert!(w.approval().is_none());
    assert_eq!(host.approvals_closed, 1);
    assert!(link.answers().is_empty());
}

#[test]
fn detaching_or_closing_the_window_denies() {
    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    w.detach_session();
    assert_eq!(
        link.answers(),
        vec![ClientAnswer::Approval {
            id: 3,
            choice: ApprovalChoice::Deny
        }]
    );
    assert!(link.detached());
    // The shell's prompt goes on the next wake.
    w.on_wake(&mut host, Instant::now());
    assert_eq!(host.approvals_closed, 1);
}

#[test]
fn focus_leaving_takes_the_choice_back_and_coming_back_pauses() {
    let (mut w, mut host, link, b, _) = window();
    ask(&mut w, &mut host, &link, 3, b);
    let t = Instant::now() + Duration::from_millis(600);
    w.approval_click(&mut host, 3, Control::Choose(Allow::Once), t);
    assert!(w.approval().unwrap().chosen().is_some());
    w.handle_input(&mut host, InputEvent::Focus(false));
    assert!(w.approval().unwrap().chosen().is_none());
    assert!(host.approvals.last().unwrap().status.contains("focus"));
    w.handle_input(&mut host, InputEvent::Focus(true));
    // The click that brought the focus back does not count.
    w.approval_click(&mut host, 3, Control::Deny, Instant::now());
    assert!(link.answers().is_empty());
}

#[test]
fn a_write_the_replay_guard_held_says_so_and_offers_no_session() {
    let (mut w, mut host, link, b, _) = window();
    let mut r = request(5, Some(b));
    r.replay_of = Some(b.0);
    r.may_grant = false;
    link.push(SessionUpdate::Approval(r));
    let t0 = Instant::now();
    w.on_wake(&mut host, t0);
    w.approval_view(&mut host, 5, Fit::Whole, t0);
    let m = host.approvals.last().expect("drawn").clone();
    assert!(m.session.is_none(), "no session choice");
    let sentence = m.replay.clone().expect("the replay guard's sentence");
    assert!(sentence.contains(&format!("in pane {}", b.0)));
    assert!(sentence.contains("text on a screen can steer a program"));
    assert!(m.lines().contains(&sentence.as_str()));
    // The session choice does nothing, by click or by key.
    let t = t0 + Duration::from_millis(600);
    w.approval_click(&mut host, 5, Control::Choose(Allow::Session), t);
    assert!(w.approval().unwrap().chosen().is_none());
    w.approval_click(
        &mut host,
        5,
        Control::Confirm,
        t + Duration::from_millis(600),
    );
    assert!(link.answers().is_empty());
}

/// A token request as the daemon sends it: no pane, no label, the name.
fn mint_request(id: u64) -> ApprovalPrompt {
    let mut r = request(id, None);
    r.control = 0;
    r.label = String::new();
    r.token = Some("ci".into());
    r.kind = ApprovalKind::MintToken;
    r.may_grant = false;
    r.bytes = crate::session::approval::MintAsk {
        rights: crate::session::approval::Rights(crate::session::approval::Rights::WRITE),
        session: Some("work".into()),
        until_ms: 1_795_788_300_000,
    }
    .encode();
    r
}

#[test]
fn a_token_request_is_given_once_after_two_steps() {
    let (mut w, mut host, link, _, typed_) = window();
    link.push(SessionUpdate::Approval(mint_request(6)));
    let t0 = Instant::now();
    w.on_wake(&mut host, t0);
    let m = host
        .approvals
        .last()
        .expect("the token request is drawn")
        .clone();
    assert!(m.text.contains("session \"work\""));
    assert!(m.session.is_none());
    assert!(m.pane.contains("no pane is marked"));
    // Nothing is marked in the window.
    assert!(w.approval_items().is_empty());
    w.approval_view(&mut host, 6, Fit::Whole, t0);
    let t = t0 + Duration::from_millis(600);
    w.approval_click(&mut host, 6, Control::Choose(Allow::Session), t);
    assert!(w.approval().unwrap().chosen().is_none());
    w.approval_click(&mut host, 6, Control::Choose(Allow::Once), t);
    w.approval_click(
        &mut host,
        6,
        Control::Confirm,
        t + Duration::from_millis(100),
    );
    assert!(link.answers().is_empty());
    w.approval_click(
        &mut host,
        6,
        Control::Confirm,
        t + Duration::from_millis(500),
    );
    assert_eq!(
        link.answers(),
        vec![ClientAnswer::Approval {
            id: 6,
            choice: ApprovalChoice::Once
        }]
    );
    assert!(typed(&typed_).is_empty());
}

#[test]
fn a_token_request_is_denied_when_the_window_detaches() {
    let (mut w, mut host, link, _, typed_) = window();
    link.push(SessionUpdate::Approval(mint_request(7)));
    w.on_wake(&mut host, Instant::now());
    assert!(w.approval().is_some());
    // Keys meant for the pane reach nothing while it is open.
    key(&mut w, &mut host, Key::Char('q'), "q");
    assert!(typed(&typed_).is_empty());
    w.detach_session();
    assert_eq!(
        link.answers(),
        vec![ClientAnswer::Approval {
            id: 7,
            choice: ApprovalChoice::Deny
        }]
    );
}
