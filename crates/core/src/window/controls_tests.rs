//! The programs that control a session window's session (session-control
//! 4.4): the mark beside the sharing pill, the list, the "Disconnect"
//! action only where the window may manage the session, the id it sends,
//! and no client count that changes.

use std::time::Instant;

use super::TerminalWindow;
use super::controls::{DISCONNECTED, HELD_TOOLTIP, NONE_ATTACHED, PROGRAMS};
use super::session_tests::{FakeLink, TestHost, attached, info};
use crate::plugins::Tone;
use crate::session::{
    ConnectionState, ControlMember, ControlTransport, KickOutcome, Rights, Role, SessionUpdate,
    ViewMode,
};

fn program(control: u64, label: &str) -> ControlMember {
    ControlMember {
        control,
        label: label.into(),
        pid: Some(4000 + u32::try_from(control).unwrap()),
        uid: Some(1000),
        transport: ControlTransport::Local,
        rights: Rights(Rights::READ_SCREEN),
        token: None,
        opened_ms: 1_764_165_900_000,
        writes: 0,
        last_write_ms: None,
        who: None,
    }
}

fn controls(w: &mut TerminalWindow, host: &mut TestHost, link: &FakeLink, l: Vec<ControlMember>) {
    link.push(SessionUpdate::Controls(l));
    w.on_wake(host, Instant::now());
}

fn status_texts(w: &TerminalWindow) -> Vec<String> {
    w.chrome_model()
        .status
        .iter()
        .map(|s| s.text.clone())
        .collect()
}

/// The titles of the open pick list.
fn list_rows(w: &TerminalWindow) -> Vec<String> {
    w.palette()
        .expect("the list is open")
        .rows()
        .iter()
        .map(|e| e.title.to_string())
        .collect()
}

/// The pick id of the open list's row that contains `text`.
fn row_id(w: &TerminalWindow, text: &str) -> String {
    w.palette()
        .expect("the list is open")
        .rows()
        .iter()
        .find(|e| e.title.contains(text))
        .and_then(|e| e.action.arg().map(str::to_owned))
        .expect("the row")
}

#[test]
fn the_mark_shows_while_programs_control_the_session() {
    // Broken, the mark would not show, would call a reader "in control",
    // would leave with the program (and flicker with the next read), or
    // would stay after its hold.
    let (mut w, mut host, link, _, _) = attached();
    let t0 = Instant::now();
    let s = std::time::Duration::from_secs;
    let before = status_texts(&w);
    assert_eq!(before.len(), 1);
    // The list the attach brings: an empty one, then one program.
    controls_at(&mut w, &mut host, &link, Vec::new(), t0);
    assert_eq!(status_texts(&w), before);
    assert!(!w.shows_controls_mark());
    controls_at(&mut w, &mut host, &link, vec![program(5, "agent")], t0);
    assert!(w.shows_controls_mark());
    let mark = w.chrome_model().status[1].clone();
    // It only reads: "read by", not "controlled by".
    assert_eq!(mark.text, "read by a program");
    assert_eq!(mark.tone, Tone::Accent);
    assert!(mark.clickable);
    assert_eq!(
        w.status_tooltip(1).unwrap().lines().next(),
        Some("Read by 1 program.")
    );
    // The chip did not change: the programs are no clients.
    assert_eq!(w.chrome_model().status[0].text, before[0]);
    let mut writer = program(6, "deploy");
    writer.rights = Rights(Rights::WRITE);
    controls_at(
        &mut w,
        &mut host,
        &link,
        vec![program(5, "agent"), writer],
        t0 + s(1),
    );
    let mark = w.chrome_model().status[1].clone();
    assert_eq!(mark.text, "controlled by 2 programs \u{b7} can type");
    assert_eq!(mark.tone, Tone::Warning);
    // The tooltip: who is attached now in a sentence, then the list.
    let tip = w.status_tooltip(1).expect("a tooltip");
    assert_eq!(tip.lines().count(), 3);
    assert!(
        tip.starts_with("Controlled by 2 programs, and at least one can type.\n"),
        "{tip}"
    );
    assert!(tip.contains("calls itself \"deploy\""));
    // Both leave: the mark is held, as it was, and says nobody is
    // attached now; a click says so in one sentence.
    let left = t0 + s(2);
    controls_at(&mut w, &mut host, &link, Vec::new(), left);
    assert!(w.shows_controls_mark());
    let mark = w.chrome_model().status[1].clone();
    assert_eq!(mark.text, "controlled by 2 programs \u{b7} can type");
    assert_eq!(w.status_tooltip(1).as_deref(), Some(HELD_TOOLTIP));
    assert!(w.controls_clicked(&mut host, 1));
    assert_eq!(w.banner(), Some(NONE_ATTACHED));
    // Wakes are asked for each moment the mark may change: first when the
    // lone reader of the first second stops counting (two programs are
    // still remembered), then at the end of the hold, when it leaves.
    let first = t0 + s(1) + crate::calm::HOLD;
    assert!(host.wakes.contains(&first), "{:?}", host.wakes);
    w.on_wake(&mut host, first);
    assert_eq!(
        w.chrome_model().status[1].text,
        "controlled by 2 programs \u{b7} can type"
    );
    let end = left + crate::calm::HOLD;
    assert!(host.wakes.contains(&end), "{:?}", host.wakes);
    w.on_wake(&mut host, end - std::time::Duration::from_millis(1));
    assert!(w.shows_controls_mark());
    w.on_wake(&mut host, end);
    assert_eq!(status_texts(&w), before);
    assert!(!w.shows_controls_mark());
}

#[test]
fn the_mark_follows_the_sharing_pill_and_both_open_their_own_list() {
    use crate::session::{RosterMember, RosterWho};
    let (mut w, mut host, link, _, _) = attached();
    let dana = RosterMember {
        client: 2,
        me: false,
        who: RosterWho::Account,
        label: "dana".into(),
        role: Role::ReadOnly,
        focused: None,
        typing: false,
    };
    link.push(SessionUpdate::Roster(vec![dana]));
    controls(&mut w, &mut host, &link, vec![program(5, "agent")]);
    assert_eq!(
        status_texts(&w),
        [
            w.chrome_model().status[0].text.clone(),
            "shared".to_owned(),
            "read by a program".to_owned()
        ]
    );
    // The pill's menu, and the mark's list.
    assert!(w.sharing_clicked(&mut host, 1, 1.0, 1.0));
    assert!(!w.controls_clicked(&mut host, 1));
    assert!(w.controls_clicked(&mut host, 2));
    assert!(list_rows(&w)[0].contains("calls itself \"agent\""));
}

#[test]
fn rows_say_what_the_daemon_measured_and_the_label_as_a_claim() {
    let (mut w, mut host, link, _, _) = attached();
    let mut a = program(5, "agent");
    a.transport = ControlTransport::Ssh;
    a.rights = Rights(Rights::READ_SCREEN | Rights::WRITE);
    a.token = Some("ci".into());
    a.writes = 3;
    a.last_write_ms = Some(1_764_166_020_000);
    let mut b = program(6, "x\" \u{b7} process 1 \u{b7} \"y\u{202e}");
    b.pid = None;
    b.transport = ControlTransport::Tls;
    b.rights = Rights(Rights::READS);
    controls(&mut w, &mut host, &link, vec![a, b]);
    // Times in UTC, named, as when the machine's zone cannot be read.
    w.programs_ui.zone = crate::shown_time::ShownZone::unread();
    w.open_programs(&mut host);
    let rows = list_rows(&w);
    assert_eq!(rows.len(), 2);
    let a = rows.iter().find(|r| r.starts_with("over SSH")).unwrap();
    assert_eq!(
        a.as_str(),
        "over SSH \u{b7} process 4005 \u{b7} calls itself \"agent\" \u{b7} may read the \
         screen, type into panes \u{b7} token \"ci\" \u{b7} connected 2025-11-26 14:05 UTC \
         \u{b7} 3 writes, the last at 2025-11-26 14:07 UTC"
    );
    let b = rows
        .iter()
        .find(|r| r.starts_with("from a paired device"))
        .unwrap();
    let measured = b.split("calls itself").next().unwrap();
    assert!(!measured.contains("process "), "{b}");
    assert!(b.contains("may read the screen, read earlier output and commands"));
    assert!(!b.chars().any(|c| c.is_control() || c == '\u{202e}'));
    assert!(
        b.starts_with(
            "from a paired device \u{b7} calls itself \"x\\\" \\u{b7} process 1 \\u{b7} \
             \\\"y\\u{202e}\" \u{b7} may read"
        ),
        "{b}"
    );
}

#[test]
fn disconnect_asks_then_sends_the_picked_programs_id() {
    let (mut w, mut host, link, _, _) = attached();
    controls(
        &mut w,
        &mut host,
        &link,
        vec![program(5, "agent"), program(6, "watcher")],
    );
    w.open_programs(&mut host);
    let id = row_id(&w, "\"watcher\"");
    w.close_palette(&mut host, false);
    w.session_picked(&mut host, PROGRAMS, &id);
    let (pid, q) = host.confirms.last().cloned().expect("a question");
    assert_eq!(q.title, "Disconnect this program?");
    assert_eq!(q.accept, "Disconnect");
    assert!(q.destructive);
    assert!(q.detail.contains("calls itself \"watcher\""));
    assert!(link.with(|s| s.kicks.is_empty()), "nothing before the yes");
    w.answer_prompt(&mut host, pid, true);
    assert_eq!(link.with(|s| s.kicks.clone()), [6]);
    // Believed on the daemon's answer only.
    assert_eq!(w.toast(), None);
    link.push(SessionUpdate::ControlKicked {
        control: 6,
        outcome: KickOutcome::Done,
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), Some(DISCONNECTED));
    // A "no" sends nothing.
    w.open_programs(&mut host);
    let id = row_id(&w, "\"agent\"");
    w.close_palette(&mut host, false);
    w.session_picked(&mut host, PROGRAMS, &id);
    let (pid, _) = host.confirms.last().cloned().unwrap();
    w.answer_prompt(&mut host, pid, false);
    assert_eq!(link.with(|s| s.kicks.clone()), [6]);
}

#[test]
fn a_list_that_changed_under_the_open_list_cannot_redirect_a_disconnect() {
    let (mut w, mut host, link, _, _) = attached();
    controls(
        &mut w,
        &mut host,
        &link,
        vec![program(5, "agent"), program(6, "watcher")],
    );
    w.open_programs(&mut host);
    let id = row_id(&w, "\"agent\"");
    // While it is open, program 5 leaves and another takes its place.
    controls(
        &mut w,
        &mut host,
        &link,
        vec![program(7, "agent"), program(6, "watcher")],
    );
    w.close_palette(&mut host, false);
    w.session_picked(&mut host, PROGRAMS, &id);
    // And again between the question and the yes.
    controls(&mut w, &mut host, &link, vec![program(8, "agent")]);
    let (pid, _) = host.confirms.last().cloned().unwrap();
    w.answer_prompt(&mut host, pid, true);
    assert_eq!(link.with(|s| s.kicks.clone()), [5]);
    // The daemon says it is gone: one plain sentence.
    link.push(SessionUpdate::ControlKicked {
        control: 5,
        outcome: KickOutcome::NotFound,
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        w.banner(),
        Some("That program is no longer connected to this session.")
    );
    // A pick of a list that is no longer open does nothing.
    w.session_picked(&mut host, PROGRAMS, &id);
    assert_eq!(host.confirms.len(), 1);
}

#[test]
fn without_the_right_to_manage_the_list_shows_and_offers_nothing() {
    for (role, no_admin) in [(Role::ReadOnly, false), (Role::ReadWrite, true)] {
        let (mut w, mut host, link, _, _) = attached();
        link.with(|s| {
            s.no_admin = no_admin;
            s.info = Some(info(
                role,
                ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            ));
        });
        link.push(SessionUpdate::Connection(ConnectionState::Connected {
            screen_mode: false,
        }));
        controls(&mut w, &mut host, &link, vec![program(5, "agent")]);
        assert_eq!(
            w.chrome_model().status.last().unwrap().text,
            "read by a program"
        );
        w.open_programs(&mut host);
        assert_eq!(list_rows(&w).len(), 1);
        let id = row_id(&w, "\"agent\"");
        w.close_palette(&mut host, false);
        w.session_picked(&mut host, PROGRAMS, &id);
        assert!(host.confirms.is_empty(), "{role:?} {no_admin}");
        assert!(link.with(|s| s.kicks.is_empty()));
    }
}

#[test]
fn a_toast_when_programs_begin_not_for_the_list_of_the_attach() {
    let (mut w, mut host, link, _, _) = attached();
    controls(&mut w, &mut host, &link, vec![program(5, "agent")]);
    assert_eq!(w.toast(), None);
    controls(&mut w, &mut host, &link, Vec::new());
    assert_eq!(w.toast(), None);
    // Within ten minutes of the last program: the mark, no toast.
    controls(&mut w, &mut host, &link, vec![program(6, "\x1b[2Jevil")]);
    assert_eq!(w.toast(), None);
    assert!(w.shows_controls_mark());
    // After a reconnect the daemon's list says what is there, not what
    // began.
    controls(&mut w, &mut host, &link, Vec::new());
    link.push(SessionUpdate::Connection(ConnectionState::Reconnecting {
        next_attempt_ms: 500,
        unacked_input: 0,
    }));
    w.on_wake(&mut host, Instant::now());
    link.push(SessionUpdate::Connection(ConnectionState::Connected {
        screen_mode: false,
    }));
    controls(&mut w, &mut host, &link, vec![program(6, "evil")]);
    assert_eq!(w.toast(), None);
}

fn controls_at(
    w: &mut TerminalWindow,
    host: &mut TestHost,
    link: &FakeLink,
    l: Vec<ControlMember>,
    at: Instant,
) {
    link.push(SessionUpdate::Controls(l));
    w.on_wake(host, at);
}

/// One quiet toast when programs begin after none for ten minutes; a
/// program that comes and goes again sooner only moves the mark.
#[test]
fn the_toast_waits_ten_minutes_after_the_last_program() {
    let (mut w, mut host, link, _, _) = attached();
    let t0 = Instant::now();
    let s = std::time::Duration::from_secs;
    controls_at(&mut w, &mut host, &link, Vec::new(), t0);
    controls_at(&mut w, &mut host, &link, vec![program(5, "a")], t0 + s(1));
    assert_eq!(w.toast(), Some("A program now controls work"));
    w.clear_toast();
    // Every later change, writes included, is quiet.
    let mut busy = program(5, "a");
    busy.writes = 9;
    controls_at(
        &mut w,
        &mut host,
        &link,
        vec![busy, program(7, "b")],
        t0 + s(2),
    );
    assert_eq!(w.toast(), None);
    controls_at(&mut w, &mut host, &link, Vec::new(), t0 + s(60));
    // Held for ten seconds, then gone.
    assert!(w.shows_controls_mark());
    w.on_wake(&mut host, t0 + s(70));
    assert!(!w.shows_controls_mark());
    // Back within ten minutes of the last one: the mark, no toast.
    controls_at(&mut w, &mut host, &link, vec![program(8, "c")], t0 + s(500));
    assert_eq!(w.toast(), None);
    assert!(w.shows_controls_mark());
    controls_at(&mut w, &mut host, &link, Vec::new(), t0 + s(501));
    // More than ten minutes after the last one: the toast again.
    controls_at(
        &mut w,
        &mut host,
        &link,
        vec![program(9, "d")],
        t0 + s(501 + 601),
    );
    assert_eq!(w.toast(), Some("A program now controls work"));
}

#[test]
fn a_guest_window_and_an_ended_link_show_no_mark() {
    let (mut w, mut host, link, _, _) = attached();
    link.with(|s| s.guest_of = Some("alex".into()));
    controls(&mut w, &mut host, &link, vec![program(5, "agent")]);
    assert!(!w.shows_controls_mark());
    // An ended link holds no mark either.
    let (mut w, mut host, link, _, _) = attached();
    controls(&mut w, &mut host, &link, vec![program(5, "agent")]);
    assert!(w.shows_controls_mark());
    link.push(SessionUpdate::Ended { code: Some(0) });
    w.on_wake(&mut host, Instant::now());
    assert!(!w.shows_controls_mark());
}

#[test]
fn the_palette_and_the_session_picker_reach_the_list() {
    let (mut w, mut host, link, _, _) = attached();
    // Nothing to list yet: one sentence.
    w.perform(
        &mut host,
        &crabitty_config::ActionRef::parse("open_palette:session_programs").unwrap(),
    )
    .unwrap();
    assert!(w.palette().is_none());
    assert_eq!(w.banner(), Some(NONE_ATTACHED));
    controls(&mut w, &mut host, &link, vec![program(5, "agent")]);
    w.perform(
        &mut host,
        &crabitty_config::ActionRef::parse("open_palette:session_programs").unwrap(),
    )
    .unwrap();
    assert_eq!(list_rows(&w).len(), 1);
    w.close_palette(&mut host, false);
    // The session picker of a session window has a row for it.
    w.sessions_listed(&mut host, None, Ok(Vec::new()));
    let picker = list_rows(&w);
    let row = picker
        .iter()
        .position(|t| t == "Programs controlling this session\u{2026}")
        .expect("the row");
    let id = w.palette().unwrap().rows()[row]
        .action
        .arg()
        .unwrap()
        .to_owned();
    w.close_palette(&mut host, false);
    w.session_picked(&mut host, 1, &id);
    assert!(list_rows(&w)[0].contains("\"agent\""));
}
