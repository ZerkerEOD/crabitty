//! A plain window reached from outside it: what it tells of itself, the
//! choice of the window a request means, a hand-over that reports its
//! outcome to whoever asked, a request for a session's window that means
//! an open window instead, and what the windows of one process show of
//! each other. The programs are real ones on real terminals; the daemon is
//! the scripted one of the hand-over tests.

use std::collections::HashMap;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use super::super::reach::{
    ANSWER_WITHIN, HandoverReport, PARENT_STEPS, Pending, STILL_CHECKED, WindowFacts, inside,
    names_a_session, parent_of, pick, window_named_by, window_of,
};
use super::super::sessions_ui::Daemon as Listed;
use super::{ECHO, End, Plan, Rig, TICK};
use crate::instance::WindowRequest;
use crate::launch::SessionWindow;
use crate::layout::WindowId;
use crate::palette::TextPrompt;
use crate::session::SessionInfo;
use crate::session::handover::Query;

fn facts(id: u64, name: &str, session: bool, pids: &[u32]) -> WindowFacts {
    WindowFacts {
        id: WindowId(id),
        name: name.into(),
        session,
        tabs: 1,
        panes: u32::try_from(pids.len()).unwrap(),
        title: String::new(),
        pids: pids.to_vec(),
    }
}

/// A parent lookup over `(child, parent)` pairs.
fn chain(pairs: &[(u32, u32)]) -> impl Fn(u32) -> Option<u32> {
    let map: HashMap<u32, u32> = pairs.iter().copied().collect();
    move |p| map.get(&p).copied()
}

#[test]
fn inside_is_true_only_for_a_process_under_a_plain_window() {
    use crabitty_ipc::Response;
    let windows = [
        facts(1, "work-1", false, &[100]),
        facts(2, "build", true, &[]),
    ];
    let up = chain(&[(300, 200), (200, 100), (900, 800)]);
    // A pane's own program, and a program started two steps under it.
    assert_eq!(inside(&windows, Some(100), &up), Response::Inside(true));
    assert_eq!(inside(&windows, Some(300), &up), Response::Inside(true));
    // A process elsewhere, one whose parents are not known, and a peer
    // the socket could not name.
    assert_eq!(inside(&windows, Some(900), &up), Response::Inside(false));
    assert_eq!(inside(&windows, Some(555), &up), Response::Inside(false));
    assert_eq!(inside(&windows, None, &up), Response::Inside(false));
    // A session window lists no programs: nothing is found in it.
    assert_eq!(
        inside(&[facts(2, "build", true, &[])], Some(100), &up),
        Response::Inside(false)
    );
    assert_eq!(inside(&[], Some(100), &up), Response::Inside(false));
}

#[test]
fn a_request_means_the_window_it_names() {
    let windows = [
        facts(1, "work-1", false, &[100]),
        facts(2, "notes", false, &[200, 201]),
        facts(3, "build", true, &[]),
    ];
    let nobody = chain(&[]);
    assert_eq!(
        pick(&windows, Some("notes"), false, None, &nobody),
        Ok(WindowId(2))
    );
    // Only the whole name counts here.
    assert_eq!(
        pick(&windows, Some("work"), false, None, &nobody).unwrap_err(),
        "no open window is named work"
    );
    assert_eq!(
        pick(&[], Some("notes"), false, Some(7), &nobody).unwrap_err(),
        "no open window is named notes"
    );
    assert_eq!(
        pick(&windows, Some("build"), true, None, &nobody).unwrap_err(),
        "build is already a session"
    );
}

#[test]
fn a_request_from_inside_the_window_is_refused_unless_it_says_nested() {
    let windows = [
        facts(1, "work-1", false, &[100]),
        facts(2, "notes", false, &[200, 201]),
    ];
    // 300 is a shell's child, 301 that one's child; 400 runs elsewhere.
    let up = chain(&[(300, 201), (301, 300), (400, 2), (2, 1)]);
    for peer in [201, 300, 301] {
        let e = pick(&windows, Some("notes"), false, Some(peer), &up).unwrap_err();
        assert!(
            e.contains("recursion") && e.contains("notes") && e.contains("--nested"),
            "{peer}: {e}"
        );
        assert_eq!(
            pick(&windows, Some("notes"), true, Some(peer), &up),
            Ok(WindowId(2)),
            "{peer} with nested"
        );
        // Another window than its own is no recursion.
        assert_eq!(
            pick(&windows, Some("work-1"), false, Some(peer), &up),
            Ok(WindowId(1))
        );
        // No name: the window it runs in.
        assert_eq!(pick(&windows, None, true, Some(peer), &up), Ok(WindowId(2)));
        assert!(pick(&windows, None, false, Some(peer), &up).is_err());
    }
    for peer in [Some(400), Some(999), None] {
        assert_eq!(
            pick(&windows, Some("notes"), false, peer, &up),
            Ok(WindowId(2)),
            "{peer:?} runs outside"
        );
        assert_eq!(
            pick(&windows, None, true, peer, &up).unwrap_err(),
            "no window was named, and the command does not run inside an open window"
        );
    }
}

#[test]
fn the_way_up_the_parents_ends_after_its_steps() {
    let steps = u32::try_from(PARENT_STEPS).unwrap();
    // 1000 is the pane's program; each next number is the child of the
    // one before.
    let pairs: Vec<(u32, u32)> = (1..=steps + 5).map(|i| (1000 + i, 999 + i)).collect();
    let up = chain(&pairs);
    let windows = [facts(1, "deep", false, &[1000])];
    assert_eq!(
        window_of(&windows, 1000 + steps, &up),
        Some(WindowId(1)),
        "the last step still counts"
    );
    assert_eq!(window_of(&windows, 1001 + steps, &up), None, "one too far");
    // Parents that go in a circle end the search too.
    let round = chain(&[(50, 51), (51, 50)]);
    assert_eq!(window_of(&windows, 50, &round), None);
    // The first process of the system is nobody's pane.
    let init = chain(&[]);
    assert_eq!(window_of(&[facts(1, "odd", false, &[1])], 1, &init), None);
}

#[test]
fn the_parent_of_a_process_is_read_from_the_system() {
    let me = std::process::id();
    assert!(parent_of(me).is_some());
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exec sleep 30"])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .spawn()
        .expect("a child");
    assert_eq!(parent_of(child.id()), Some(me));
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(parent_of(u32::MAX), None, "no such process");
}

/// A shell with a child and a grandchild that say who they are.
const FAMILY: &str = "sh -c 'sleep 30 & echo $! > grandchild; wait' & echo $! > child; \
    echo ready; exec cat";

#[test]
fn a_program_inside_the_window_is_found_by_its_parents() {
    let mut r = Rig::new(Plan::default(), &[FAMILY]);
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let read = |r: &Rig, file: &str| -> Option<u32> {
        std::fs::read_to_string(r.home.0.join(file))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    r.until("the family", |r| {
        read(r, "child").is_some() && read(r, "grandchild").is_some()
    });
    let child = read(&r, "child").unwrap();
    let grandchild = read(&r, "grandchild").unwrap();
    let f = r.w.reach_facts();
    assert_eq!(f.pids, r.pids());
    let name = f.name.clone();
    let windows = [f];
    for inside in [r.pids()[0], child, grandchild] {
        let e = pick(&windows, Some(&name), false, Some(inside), &parent_of).unwrap_err();
        assert!(e.contains("recursion"), "{inside}: {e}");
        assert_eq!(
            pick(&windows, Some(&name), true, Some(inside), &parent_of),
            Ok(r.w.id())
        );
        assert_eq!(
            pick(&windows, None, true, Some(inside), &parent_of),
            Ok(r.w.id())
        );
    }
    // This test's own process is not in the window.
    let outside = std::process::id();
    assert_eq!(
        pick(&windows, Some(&name), false, Some(outside), &parent_of),
        Ok(r.w.id())
    );
    assert!(pick(&windows, None, true, Some(outside), &parent_of).is_err());
}

#[test]
fn a_window_tells_its_name_its_tabs_and_its_panes() {
    let mut r = Rig::bare(Plan::default(), &[ECHO, ECHO, ECHO]);
    r.run("new_tab").expect("a new tab");
    let f = r.w.reach_facts();
    assert_eq!(f.name, r.w.window_name());
    assert_eq!((f.tabs, f.panes, f.session), (2, 2, false));
    assert_eq!(f.pids.len(), 2);
    assert!(!f.title.chars().any(char::is_control));
    let listed = f.listed().expect("a plain window is listed");
    assert_eq!(
        (listed.name.as_str(), listed.tabs, listed.panes),
        (f.name.as_str(), 2, 2)
    );
    // A parked pane still counts: it goes over with the others.
    r.run("park_pane").expect("parks");
    assert_eq!(r.w.parked_panes().len(), 1);
    let f = r.w.reach_facts();
    let mut pids = r.pids();
    assert_eq!(usize::try_from(f.panes).unwrap(), pids.len());
    let mut told = f.pids.clone();
    told.sort_unstable();
    pids.sort_unstable();
    assert_eq!(told, pids);
}

#[test]
fn a_hand_over_asked_from_outside_reports_the_sessions_name() {
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let name = r.w.window_name().to_owned();
    let rx =
        r.w.promote_for_request(&mut r.host, true, None)
            .expect("starts");
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty), "not known yet");
    let mut got = None;
    r.until("the report", |_| {
        got = rx.try_recv().ok();
        got.is_some()
    });
    assert_eq!(got, Some(HandoverReport::Session(name.clone())));
    assert!(r.w.is_session(), "the window shows the session");
    assert!(!r.host.closed, "and stays open");
    // It is a session now: neither listed nor handed over again.
    let f = r.w.reach_facts();
    assert!(f.session && f.listed().is_none() && f.pids.is_empty());
    let again = r.w.promote_for_request(&mut r.host, true, None);
    assert!(
        again
            .as_ref()
            .is_err_and(|e| e.ends_with("is already a session")),
        "{again:?}"
    );
    // The session's own name is what it tells from now on.
    let shown = f.name.clone();
    assert_eq!(
        pick(&[f], Some(&shown), true, None, &parent_of).unwrap_err(),
        format!("{shown} is already a session")
    );
}

#[test]
fn a_hand_over_under_another_name_that_closes_the_window() {
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let rx =
        r.w.promote_for_request(&mut r.host, false, Some("notes.7"))
            .expect("starts");
    assert_eq!(r.w.window_name(), "notes.7");
    r.until("the window to close", |r| r.host.closed);
    assert_eq!(rx.try_recv(), Ok(HandoverReport::Session("notes.7".into())));
    assert_eq!(
        r.daemon.seen(|s| s.reserves[0].name.clone()),
        "notes.7",
        "the daemon was asked for that name"
    );
    assert!(!r.hung_up(), "the program was not signalled");
}

#[test]
fn a_hand_over_that_fails_reports_why_and_changes_nothing() {
    let mut r = Rig::new(
        Plan {
            connect: Some("The session daemon is not running."),
            ..Plan::default()
        },
        &[ECHO],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let name = r.w.window_name().to_owned();
    let rx =
        r.w.promote_for_request(&mut r.host, true, Some("other"))
            .expect("starts");
    let mut got = None;
    r.until("the report", |_| {
        got = rx.try_recv().ok();
        got.is_some()
    });
    assert_eq!(
        got,
        Some(HandoverReport::Failed(
            "The session daemon is not running.".into()
        ))
    );
    assert_eq!(r.w.window_name(), name, "its first name is back");
    assert!(!r.w.is_session() && !r.w.handover_active() && !r.host.closed);
    assert_eq!(r.w.reach_facts().pids, r.pids());
    r.type_text("still here");
    r.ready(pane, "still here");

    // A step later than the first: the same.
    let mut r = Rig::new(
        Plan {
            end: End::Failed,
            ..Plan::default()
        },
        &[ECHO],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let name = r.w.window_name().to_owned();
    let rx =
        r.w.promote_for_request(&mut r.host, false, None)
            .expect("starts");
    let mut got = None;
    r.until("the report", |_| {
        got = rx.try_recv().ok();
        got.is_some()
    });
    assert!(matches!(got, Some(HandoverReport::Failed(_))), "{got:?}");
    assert_eq!(r.w.window_name(), name);
    assert!(!r.w.is_session() && !r.host.closed);
    r.type_text("as before");
    r.ready(pane, "as before");
}

#[test]
fn a_request_that_cannot_start_says_why_and_keeps_the_name() {
    let mut a = Rig::new(Plan::default(), &[ECHO]);
    let b = Rig::new(Plan::default(), &[ECHO]);
    let name = a.w.window_name().to_owned();
    let e =
        a.w.promote_for_request(&mut a.host, true, Some("two words"))
            .unwrap_err();
    assert!(e.starts_with("a window name is 1 to 64"), "{e}");
    let taken = b.w.window_name().to_owned();
    let e =
        a.w.promote_for_request(&mut a.host, true, Some(&taken))
            .unwrap_err();
    assert_eq!(e, format!("another open window is named {taken}"));
    // No way to the daemon: nothing starts and the new name is not kept.
    a.w.set_handover_connector(None);
    if crate::instance::handover_connector().is_none() {
        let e =
            a.w.promote_for_request(&mut a.host, true, Some("fresh"))
                .unwrap_err();
        assert_eq!(e, "sessions are not set up in this program");
    }
    assert_eq!(a.w.window_name(), name);
    assert!(!a.w.handover_active());
}

#[test]
fn a_second_request_does_not_stop_the_hand_over_that_runs() {
    let mut r = Rig::new(
        Plan {
            wait: true,
            ..Plan::default()
        },
        &[ECHO],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let name = r.w.window_name().to_owned();
    let rx =
        r.w.promote_for_request(&mut r.host, true, None)
            .expect("starts");
    let e =
        r.w.promote_for_request(&mut r.host, true, Some("other"))
            .unwrap_err();
    assert_eq!(e, "the window is already becoming a session");
    assert_eq!(r.w.window_name(), name);
    r.daemon.plan(|p| p.wait = false);
    let mut got = None;
    r.until("the report", |_| {
        got = rx.try_recv().ok();
        got.is_some()
    });
    assert_eq!(got, Some(HandoverReport::Session(name)));
}

#[test]
fn an_outcome_that_stays_unknown_is_answered_after_the_wait() {
    let mut r = Rig::new(
        Plan {
            end: End::Lost,
            ..Plan::default()
        },
        &[TICK],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "tick 3");
    let rx =
        r.w.promote_for_request(&mut r.host, true, None)
            .expect("starts");
    r.until("the unknown outcome", |r| {
        r.w.banner()
            .is_some_and(|b| b.starts_with("The session daemon has not answered"))
    });
    let start = Instant::now();
    let mut waiting: Pending<&str> = Pending::default();
    let due = waiting.push(rx, "first", start);
    assert_eq!(due, start + ANSWER_WITHIN);
    assert_eq!(waiting.next_deadline(), Some(due));
    r.wake();
    assert!(waiting.ready(start + Duration::from_secs(1)).is_empty());
    assert!(!waiting.is_empty());
    assert_eq!(
        waiting.ready(due),
        vec![("first", Err(STILL_CHECKED.to_owned()))]
    );
    assert!(waiting.is_empty() && waiting.next_deadline().is_none());
    // The window goes on by itself once the daemon answers.
    assert!(r.w.handover_active());
    r.daemon.plan(|p| p.queries.push_back(Query::Unknown));
    r.settled();
    assert!(!r.w.is_session() && !r.host.closed);
}

#[test]
fn waiting_answers_come_when_their_outcome_does() {
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    let mut gone = Rig::new(
        Plan {
            wait: true,
            ..Plan::default()
        },
        &[ECHO],
    );
    let name = r.w.window_name().to_owned();
    let now = Instant::now();
    let mut waiting: Pending<u8> = Pending::default();
    let rx =
        r.w.promote_for_request(&mut r.host, true, None)
            .expect("starts");
    waiting.push(rx, 1, now);
    let rx = gone
        .w
        .promote_for_request(&mut gone.host, true, None)
        .expect("starts");
    waiting.push(rx, 2, now);
    // The second window closes before its hand-over ended.
    gone.daemon.plan(|p| p.wait = false);
    drop(gone);
    let mut answers = Vec::new();
    r.until("both answers", |_| {
        answers.extend(waiting.ready(Instant::now()));
        answers.len() == 2
    });
    answers.sort_by_key(|(n, _)| *n);
    assert_eq!(answers[0], (1, Ok(name)));
    assert_eq!(
        answers[1],
        (
            2,
            Err("the window closed before it became a session".into())
        )
    );
}

/// The Sessions list of `r` for the local daemon without sessions: its
/// rows' titles.
fn listed(r: &mut Rig) -> Vec<String> {
    r.w.sessions_listed_with(&mut r.host, Listed::Local, Ok(Vec::new()), &[]);
    r.w.palette()
        .expect("the list is open")
        .rows()
        .iter()
        .map(|e| e.title.to_string())
        .collect()
}

/// Chooses the row of the open list whose title starts with `start`.
fn choose(r: &mut Rig, start: &str) {
    let index =
        r.w.palette()
            .expect("the list is open")
            .rows()
            .iter()
            .find(|e| e.title.starts_with(start))
            .and_then(|e| e.action.arg().map(str::to_owned))
            .expect("the row");
    r.w.close_palette(&mut r.host, false);
    r.w.session_picked(&mut r.host, 1, &index);
}

#[test]
fn the_sessions_list_shows_the_open_windows_that_are_not_sessions() {
    let mut a = Rig::new(Plan::default(), &[ECHO, ECHO]);
    let mut b = Rig::new(Plan::default(), &[ECHO]);
    b.w.share_process_state(a.w.process.clone());
    a.wake();
    b.wake();
    let (an, bn) = (a.w.window_name().to_owned(), b.w.window_name().to_owned());
    let rows = listed(&mut a);
    let own = format!("{an}  \u{b7}  this window, not a session yet, 2 tabs, 2 panes");
    let other = format!("{bn}  \u{b7}  open window, not a session yet, 1 tab, 1 pane");
    assert!(rows.contains(&own), "{rows:?}");
    assert!(rows.contains(&other), "{rows:?}");
    // A rename shows at once; a window that is gone is not listed.
    assert!(b.w.set_window_name("mail"));
    b.wake();
    let rows = listed(&mut a);
    assert!(rows.iter().any(|t| t.starts_with("mail  ")), "{rows:?}");
    assert!(!rows.contains(&other));

    // Choosing the other window's row makes that window a session, where
    // it is.
    choose(&mut a, "mail  ");
    assert!(!a.w.handover_active(), "not this window");
    b.until("the other window's session", |b| b.w.is_session());
    assert_eq!(b.daemon.seen(|s| s.reserves[0].name.clone()), "mail");
    assert!(!b.host.closed);
    b.wake();
    let rows = listed(&mut a);
    assert!(!rows.iter().any(|t| t.starts_with("mail  ")), "{rows:?}");
    assert!(rows.contains(&own));

    // Choosing its own row does the same for this window.
    choose(&mut a, &an);
    a.until("this window's session", |a| a.w.is_session());
    assert!(!a.host.closed);

    // A window that closed meanwhile: the list says so.
    let mut c = Rig::new(Plan::default(), &[ECHO]);
    let mut d = Rig::new(Plan::default(), &[ECHO]);
    d.w.share_process_state(c.w.process.clone());
    c.wake();
    d.wake();
    let dn = d.w.window_name().to_owned();
    let rows = listed(&mut c);
    assert!(rows.iter().any(|t| t.starts_with(&dn)), "{rows:?}");
    drop(d);
    choose(&mut c, &dn);
    assert_eq!(c.w.banner(), Some("That window has closed."));
    let rows = listed(&mut c);
    assert!(!rows.iter().any(|t| t.starts_with(&dn)), "{rows:?}");
}

#[test]
fn a_window_asked_by_another_says_why_it_cannot_become_a_session() {
    let mut a = Rig::new(Plan::default(), &[ECHO]);
    let mut b = Rig::new(
        Plan {
            connect: Some("The session daemon is not running."),
            ..Plan::default()
        },
        &[ECHO],
    );
    b.w.share_process_state(a.w.process.clone());
    a.wake();
    b.wake();
    let bn = b.w.window_name().to_owned();
    listed(&mut a);
    choose(&mut a, &bn);
    b.until("the reason", |b| {
        b.w.banner()
            .is_some_and(|t| t.contains("The session daemon is not running."))
    });
    assert!(!b.w.is_session());
    assert_eq!(a.w.banner(), None, "the asking window says nothing");
}

#[test]
fn a_plain_window_shows_its_name_where_a_session_window_shows_its_sessions() {
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    let name = r.w.window_name().to_owned();
    let chip = |r: &Rig| r.w.chrome_model().status.first().map(|s| s.text.clone());
    assert_eq!(chip(&r), Some(name.clone()));

    // The rename action asks with the name it has.
    r.run("rename_window").expect("opens");
    let p = r.w.palette().expect("a prompt");
    assert_eq!(p.prompt, Some(TextPrompt::WindowName { session: false }));
    assert_eq!(p.query, name);
    r.w.close_palette(&mut r.host, false);

    r.w.window_name_answered(&mut r.host, " notes ");
    assert_eq!(r.w.window_name(), "notes");
    assert_eq!(chip(&r), Some("notes".into()));
    r.w.window_name_answered(&mut r.host, "two words");
    assert_eq!(r.w.window_name(), "notes");
    assert_eq!(
        r.w.banner(),
        Some("A window name is 1 to 64 letters, digits, '.', '_' or '-'")
    );
    let other = Rig::new(Plan::default(), &[ECHO]);
    let taken = other.w.window_name().to_owned();
    r.w.window_name_answered(&mut r.host, &taken);
    assert_eq!(r.w.window_name(), "notes");
    assert_eq!(
        r.w.banner(),
        Some(format!("Another open window is named {taken}.").as_str())
    );
    // Nothing typed: nothing changes.
    r.w.window_name_answered(&mut r.host, "  ");
    assert_eq!(r.w.window_name(), "notes");

    // The session it becomes has the new name, and the place then shows
    // the session.
    r.run("session_promote").expect("starts");
    r.until("the session", |r| r.w.is_session());
    assert_eq!(r.daemon.seen(|s| s.reserves[0].name.clone()), "notes");
    assert_eq!(r.w.chrome_model().status.len(), 1, "the session's chip");
}

/// What `attach -t NAME --window` asks the instance for.
fn asks(name: &str) -> WindowRequest {
    WindowRequest {
        session: Some(SessionWindow {
            session: Some(name.into()),
            ..SessionWindow::default()
        }),
        ..WindowRequest::default()
    }
}

fn session(id: u64, name: &str, dormant: bool) -> SessionInfo {
    SessionInfo {
        id: crabitty_session_proto::ids::SessionId(id),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: crabitty_session_proto::intent::SizePolicy::Smallest,
        clients: 0,
        created_ms: id,
        last_attached_ms: None,
        dormant,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

#[test]
fn a_request_for_a_sessions_window_may_mean_an_open_window_of_that_name() {
    let w = [
        facts(1, "work", false, &[10]),
        facts(2, "worker", false, &[20]),
        facts(3, "notes", true, &[]),
        facts(4, "mail", false, &[40]),
    ];
    let means = |r: &WindowRequest| window_named_by(&w, r);
    // The window of that name, else the only one whose name starts so.
    assert_eq!(means(&asks("work")), Some(WindowId(1)));
    assert_eq!(means(&asks("worker")), Some(WindowId(2)));
    assert_eq!(means(&asks("ma")), Some(WindowId(4)));
    // Several start so: none of them is meant.
    assert_eq!(means(&asks("wor")), None);
    // A window that shows a session already is not handed over.
    assert_eq!(means(&asks("notes")), None);
    assert_eq!(means(&asks("no")), None);
    assert_eq!(means(&asks("absent")), None);

    // Only a session of this machine that exists already can be an open
    // window: not another host's, not a paired device's, not a tmux
    // server's, not a new one, not "the most recent one", and never an
    // ordinary new window.
    let with = |change: fn(&mut SessionWindow)| {
        let mut r = asks("work");
        change(r.session.as_mut().unwrap());
        r
    };
    assert_eq!(means(&with(|s| s.host = Some("build".into()))), None);
    assert_eq!(means(&with(|s| s.paired = Some("phone".into()))), None);
    // Nor another account's session of that name.
    assert_eq!(means(&with(|s| s.of = Some("dana".into()))), None);
    assert_eq!(means(&with(|s| s.tmux = true)), None);
    assert_eq!(means(&with(|s| s.new = true)), None);
    assert_eq!(means(&with(|s| s.session = None)), None);
    assert_eq!(means(&with(|s| s.session = Some("tmux:work".into()))), None);
    assert_eq!(means(&WindowRequest::default()), None);
    // The role and the view do not matter.
    assert_eq!(
        means(&with(|s| {
            s.read_only = true;
            s.independent = true;
        })),
        Some(WindowId(1))
    );
}

#[test]
fn a_session_of_that_name_always_wins_over_a_window() {
    let list = |names: &[&str]| -> Result<Vec<SessionInfo>, String> {
        Ok(names
            .iter()
            .zip(1..)
            .map(|(n, id)| session(id, n, false))
            .collect())
    };
    assert!(names_a_session("work", &list(&["work"])));
    assert!(names_a_session("wo", &list(&["mail", "work"])));
    // Several sessions start so: the attach says which, the window is
    // not taken instead.
    assert!(names_a_session("wo", &list(&["work", "world"])));
    assert!(!names_a_session("work", &list(&["mail"])));
    assert!(!names_a_session("work", &list(&[])));
    // A saved session that does not run is not attached by its name.
    assert!(!names_a_session(
        "work",
        &Ok(vec![session(1, "work", true)])
    ));
    // No list (the session service does not run): no session.
    assert!(!names_a_session("work", &Err("not running".into())));
}

/// A window, the listing its request waits for, and the request.
fn claimed(
    plan: Plan,
    token: Option<&str>,
) -> (
    Rig,
    std::sync::mpsc::Sender<Result<Vec<SessionInfo>, String>>,
    WindowRequest,
) {
    let mut r = Rig::new(plan, &[ECHO]);
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let mut request = asks(r.w.window_name());
    request.activation_token = token.map(str::to_owned);
    let (tx, rx) = std::sync::mpsc::channel();
    r.w.reach_claim(rx, request.clone());
    (r, tx, request)
}

#[test]
fn a_request_named_like_the_window_hands_it_over_and_shows_it() {
    let (mut r, tx, _) = claimed(Plan::default(), Some("token-1"));
    // Nothing happens before the sessions are known.
    r.wake();
    assert!(!r.w.handover_active() && r.host.presented.is_empty());
    tx.send(Ok(vec![session(1, "another", false)])).unwrap();
    r.until("the session", |r| r.w.is_session());
    assert!(!r.host.closed, "the window stays open");
    assert!(r.host.windows.is_empty(), "no second window opens");
    assert_eq!(
        r.host.presented,
        [Some("token-1".to_owned())],
        "the window is brought to the front with the launch's token"
    );
    assert!(!r.hung_up(), "the program was not signalled");
}

#[test]
fn a_request_from_inside_the_window_is_not_refused_as_recursion() {
    // The window is the session's window afterwards, not a view of the
    // session inside itself: where the request came from does not matter.
    let (mut r, tx, _) = claimed(Plan::default(), None);
    tx.send(Err("The session daemon is not running.".into()))
        .unwrap();
    r.until("the session", |r| r.w.is_session());
    assert_eq!(r.host.presented, [None]);
    assert!(r.host.windows.is_empty());
}

#[test]
fn a_session_of_that_name_opens_in_its_own_window_as_before() {
    let (mut r, tx, request) = claimed(Plan::default(), Some("token-2"));
    let name = r.w.window_name().to_owned();
    tx.send(Ok(vec![session(7, &name, false)])).unwrap();
    r.wake();
    assert_eq!(r.host.windows, [request]);
    assert!(r.host.presented.is_empty());
    assert!(!r.w.handover_active() && !r.w.is_session());
    assert_eq!(r.w.banner(), None);
    // The request is answered once.
    r.wake();
    assert_eq!(r.host.windows.len(), 1);
}

#[test]
fn a_window_that_cannot_become_a_session_says_why_and_is_shown() {
    let (mut r, tx, _) = claimed(
        Plan {
            connect: Some("The session daemon is not running."),
            ..Plan::default()
        },
        None,
    );
    tx.send(Ok(Vec::new())).unwrap();
    r.until("the reason", |r| {
        r.w.banner()
            .is_some_and(|t| t.contains("The session daemon is not running."))
    });
    assert!(!r.w.is_session());
    assert!(r.host.windows.is_empty());
    assert_eq!(r.host.presented, [None]);
}

#[test]
fn requests_that_arrive_together_hand_the_window_over_once() {
    let (mut r, tx, mut request) = claimed(Plan::default(), Some("first"));
    request.activation_token = Some("second".into());
    let (_unused, rx) = std::sync::mpsc::channel();
    r.w.reach_claim(rx, request);
    tx.send(Ok(Vec::new())).unwrap();
    r.until("the session", |r| r.w.is_session());
    assert_eq!(
        r.host.presented,
        [Some("first".to_owned()), Some("second".to_owned())]
    );
    assert_eq!(r.daemon.seen(|s| s.reserves.len()), 1, "one hand-over");
    assert!(r.host.windows.is_empty());
}

#[test]
fn a_window_that_became_a_session_meanwhile_lets_the_request_through() {
    let (mut r, tx, request) = claimed(Plan::default(), None);
    r.run("session_promote").expect("starts");
    r.until("the session", |r| r.w.is_session());
    // The list was made before the session existed.
    tx.send(Ok(Vec::new())).unwrap();
    r.wake();
    assert_eq!(r.host.windows, [request]);
    assert!(r.host.presented.is_empty());
}

#[test]
fn a_request_without_a_way_to_list_sessions_opens_a_window_as_before() {
    // No session connector is installed in these tests.
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    let request = asks(r.w.window_name());
    r.w.open_session_or_hand_over(&mut r.host, request.clone());
    assert_eq!(r.host.windows, [request]);
    r.wake();
    assert!(!r.w.handover_active() && r.host.presented.is_empty());
}

// ------------------------------------------------- the overview's reach

use super::super::overview::{BRING_OLDER, promote_failed, promote_question};
use super::super::overview_model::BringTarget;
use super::super::reach::FocusAsk;

/// Tab 7 of session 3 ("build") of this computer's daemon, called "logs".
fn build_tab() -> BringTarget {
    use crabitty_session_proto::ids::{SessionId, TabId};
    use crabitty_session_proto::move_in::MoveWhat;
    BringTarget {
        daemon: crate::session::OverviewTarget::Local,
        session: SessionId(3),
        session_name: "build".into(),
        what: MoveWhat::Tab {
            session: SessionId(3),
            tab: TabId(7),
        },
        label: "logs".into(),
        single_tab: true,
        dormant: false,
        tmux: false,
        open_here: None,
    }
}

#[test]
fn another_window_comes_forward_with_the_asking_windows_token() {
    // Broken: the window asked through the board would come forward
    // without the asking window's token (a compositor that guards the
    // focus then refuses it), or with another one.
    let mut a = Rig::new(Plan::default(), &[ECHO]);
    let mut b = Rig::new(Plan::default(), &[ECHO]);
    b.w.share_process_state(a.w.process.clone());
    a.wake();
    b.wake();
    let (id, tab, pane) = (b.w.id(), b.w.active_tab(), b.w.focused_pane());
    let ask = FocusAsk::Local { tab, pane };
    assert!(
        a.w.process
            .with_windows(|board| board.ask_focus(id, ask, Some("tok-a".into())))
    );
    assert!(b.host.presented.is_empty(), "on its next wake");
    b.wake();
    assert_eq!(b.host.presented, [Some("tok-a".to_owned())]);
    // Without a token: presented without one.
    assert!(
        a.w.process
            .with_windows(|board| board.ask_focus(id, ask, None))
    );
    b.wake();
    assert_eq!(b.host.presented, [Some("tok-a".to_owned()), None]);
}

#[test]
fn a_plain_window_becomes_a_session_then_takes_what_it_was_to_bring() {
    // Broken: the window would not ask first, would bring before it shows
    // the session (the daemon has nothing to bring it into), or would
    // forget the bring once it became a session.
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    r.w.overview_bring(&mut r.host, build_tab());
    let (pid, q) = r.host.confirms.last().cloned().expect("asked first");
    assert_eq!(q, promote_question("logs"));
    assert_eq!(
        q.detail,
        "This window becomes a session so that 'logs' can join it."
    );
    assert!(!r.w.handover_active(), "nothing before the answer");
    r.w.answer_prompt(&mut r.host, pid, true);
    r.until("the session", |r| r.w.is_session());
    // The scripted daemon's link cannot move tabs (as an older daemon):
    // the bring went to it once the window showed the session, and its
    // refusal is said.
    r.until("the bring", |r| r.w.banner() == Some(BRING_OLDER));
    assert!(!r.host.closed, "the window stays");
}

#[test]
fn a_bring_whose_hand_over_fails_is_dropped_with_a_sentence() {
    // Broken: a bring would wait for ever for a session that never came,
    // or a later bring would be refused as already on its way.
    let mut r = Rig::new(
        Plan {
            connect: Some("The session daemon is not running."),
            ..Plan::default()
        },
        &[ECHO],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    r.w.overview_bring(&mut r.host, build_tab());
    let (pid, _) = r.host.confirms.last().cloned().expect("asked first");
    r.w.answer_prompt(&mut r.host, pid, true);
    let said = promote_failed("logs", "The session daemon is not running.");
    assert_eq!(
        said,
        "This window did not become a session, so 'logs' was not brought here: The session \
         daemon is not running."
    );
    r.until("the reason", |r| r.w.banner() == Some(said.as_str()));
    assert!(!r.w.is_session());
    // Nothing waits any more: a new bring asks again.
    r.w.overview_bring(&mut r.host, build_tab());
    assert_eq!(r.host.confirms.len(), 2);
}
