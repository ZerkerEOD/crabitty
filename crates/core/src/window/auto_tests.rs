//! Windows that are sessions only because new windows are kept running:
//! the one decision for every way a window comes to be, the fallback to an
//! ordinary window, the last shell's exit under each `shell.on_exit`, every
//! case of `sessions.on_idle_close`, a tab that leaves its session, a
//! window from a record as a session, and the record's new form. Against
//! a scripted link and a host that records what it was asked.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::model::{ConfirmClose, InstanceOpen, OnClose, OnExit, OnIdleClose};
use crabitty_config::{ActionRef, Config};
use crabitty_pty::WinSize;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::intent::{Intent, Launch, SizePolicy};
use crabitty_session_proto::layout::PaneFacts;
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::super::session_tests::{FakeLink, NoWake, TestHost, local_window, split_layout};
use super::super::{QuitPlan, quit_plan};
use super::*;
use crate::instance::{Birth, Instance, OpenTarget, WindowRequest, window_birth};
use crate::launch::SessionWindow;
use crate::layout::PaneId;
use crate::session::{
    BrokenTab, ConnectionState, ControlMember, ControlTransport, LayoutView, Rights, Role,
    RosterMember, RosterWho, SessionUpdate,
};
use crate::session_layout::{Effect, IntentCtx, SessionLayout};
use crate::window_registry::{
    Document, InstanceId, PaneRecord, SessionStamp, SnapshotKind, WindowKind, WindowRecord, decode,
    encode,
};
use crate::{LaunchOptions, Pane};

// ------------------------------------------------------------- helpers

fn config() -> Config {
    let mut c = Config::default();
    c.window.padding = 0;
    c.sessiond.default_persistent = true;
    c
}

/// What an `auto` window was opened for: a shell in `/tmp`.
fn auto_request() -> WindowRequest {
    WindowRequest {
        working_directory: Some("/tmp".into()),
        session: Some(SessionWindow {
            session: Some("session-".into()),
            new: true,
            auto: true,
            ..SessionWindow::default()
        }),
        ..WindowRequest::default()
    }
}

/// What a session the person asked for by name was opened for.
fn named_request() -> WindowRequest {
    WindowRequest {
        session: Some(SessionWindow {
            session: Some("work".into()),
            ..SessionWindow::default()
        }),
        ..WindowRequest::default()
    }
}

/// The requests the window's spawner was given.
type Spawned = Arc<Mutex<Vec<crate::instance::PaneRequest>>>;

/// A window on `link`, opened for `request`, whose spawner records what it
/// was asked to start (and starts a blank pane).
fn window_for(
    c: Config,
    link: &FakeLink,
    request: &WindowRequest,
) -> (TerminalWindow, TestHost, Spawned) {
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads");
    let surface = SurfaceSize {
        width: 1000,
        height: 700,
        scale: Scale(1.0),
    };
    let pane = TerminalWindow::session_placeholder(&c, "Connecting", Arc::new(NoWake));
    let renderer = Renderer::new(fonts, crate::apply::render_options(&c), surface);
    let mut w = TerminalWindow::new(c, pane, renderer);
    w.disable_discovery();
    let spawned: Spawned = Arc::default();
    let seen = spawned.clone();
    w.set_pane_spawner(Box::new(move |req| {
        seen.lock().unwrap().push(req.clone());
        Ok(blank())
    }));
    let mut host = TestHost::default();
    w.attach_session_for(&mut host, Box::new(link.clone()), request);
    (w, host, spawned)
}

fn blank() -> Pane {
    TerminalWindow::session_placeholder(&Config::default(), "", Arc::new(NoWake))
}

/// What the daemon says of a pane: whether a program runs in it.
fn fact(p: PaneId, running: Option<bool>) -> (PaneId, PaneFacts) {
    (
        p,
        PaneFacts {
            pane: crabitty_session_proto::ids::PaneId(p.0),
            instance: crabitty_session_proto::ids::Instance(1),
            profile: None,
            program: "sh".into(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: running,
            monitor_activity: false,
            monitor_silence_s: 0,
        },
    )
}

fn layout(
    name: &str,
    l: SessionLayout,
    rev: u64,
    facts: Vec<(PaneId, PaneFacts)>,
) -> SessionUpdate {
    SessionUpdate::Layout(Box::new(LayoutView {
        name: name.into(),
        layout: l,
        rev,
        facts,
        daemon_now_ms: 0,
        received: Instant::now(),
    }))
}

fn me() -> RosterMember {
    RosterMember {
        client: 1,
        me: true,
        who: RosterWho::Owner,
        label: "me".into(),
        role: Role::ReadWrite,
        focused: None,
        typing: false,
    }
}

fn program() -> ControlMember {
    ControlMember {
        control: 7,
        label: "an agent".into(),
        pid: Some(4007),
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

/// A window opened for `request` that shows the session "session-1" of
/// two panes whose programs are as `running` says, with the first list of
/// who is attached (only this window), in a shell that has the close
/// question.
fn shown(
    c: Config,
    request: &WindowRequest,
    running: Option<bool>,
) -> (TerminalWindow, TestHost, FakeLink) {
    let link = FakeLink::default();
    let (mut w, mut host, _) = window_for(c, &link, request);
    let (l, a, b) = split_layout();
    link.push(layout(
        "session-1",
        l,
        1,
        vec![fact(a, Some(false)), fact(b, running)],
    ));
    link.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    link.push(SessionUpdate::Roster(vec![me()]));
    w.on_wake(&mut host, Instant::now());
    host.close_dialog = true;
    (w, host, link)
}

fn idle(c: Config) -> (TerminalWindow, TestHost, FakeLink) {
    shown(c, &auto_request(), Some(false))
}

fn on_idle(policy: OnIdleClose) -> Config {
    let mut c = config();
    c.sessions.on_idle_close = policy;
    c
}

/// The session was told to end.
fn told_to_end(link: &FakeLink) -> bool {
    link.intents().iter().any(|i| {
        matches!(
            i,
            Intent::CloseTab {
                confirmed: true,
                ..
            }
        )
    })
}

/// Closing let go of the session: the window closed, the session stays.
fn let_go(w: &mut TerminalWindow, host: &mut TestHost, link: &FakeLink) {
    assert!(w.close_requested(host), "the window closes at once");
    assert!(host.asked.is_empty(), "no question");
    assert!(link.detached() && !told_to_end(link), "the session stays");
}

/// A session that is not the window's own only is never ended by
/// `sessions.on_idle_close`: closing asks, as for any session window, and
/// nothing has happened to the session yet.
fn asked_not_ended(w: &mut TerminalWindow, host: &mut TestHost, link: &FakeLink) {
    assert!(!w.close_requested(host), "the window stays while it asks");
    assert_eq!(host.asked.len(), 1, "the question");
    assert!(
        !link.detached() && !told_to_end(link),
        "the session is as it was"
    );
}

// ---------------------------------------------------- one decision point

#[test]
fn with_the_default_off_only_a_persistent_profile_makes_a_session() {
    let mut c = Config::default();
    c.sessiond.default_persistent = false;
    let launch = LaunchOptions::default();
    for b in [
        Birth::Launch(&launch),
        Birth::Ipc {
            profile: None,
            command: false,
        },
        Birth::NewWindow { profile: None },
        Birth::NewTabFromPlain { profile: None },
        Birth::Restore,
        Birth::Layout,
        Birth::TabMove { from_session: None },
        Birth::Plugin {
            profile: None,
            command: false,
        },
    ] {
        assert_eq!(window_birth(&c, &b), None, "{b:?}");
    }
    c.profile.insert(
        "keep".into(),
        crabitty_config::model::Profile {
            persistent: true,
            ..Default::default()
        },
    );
    let keep = Some("keep");
    for b in [
        Birth::Ipc {
            profile: keep,
            command: true,
        },
        Birth::NewWindow { profile: keep },
        Birth::NewTabFromPlain { profile: keep },
        Birth::Plugin {
            profile: keep,
            command: false,
        },
    ] {
        let w = window_birth(&c, &b).unwrap_or_else(|| panic!("{b:?}"));
        assert!(w.new && !w.auto, "{b:?}");
        assert_eq!(w.session.as_deref(), Some("keep-"), "{b:?}");
    }
}

#[test]
fn with_the_default_on_every_origin_decides_as_written() {
    let c = config();
    let auto = |b: Birth<'_>| window_birth(&c, &b).is_some_and(|w| w.auto && w.new);
    let ordinary = |b: Birth<'_>| window_birth(&c, &b).is_none();
    // The first window of a process.
    assert!(auto(Birth::Launch(&LaunchOptions::default())));
    // Start-up measurements and a process of its own are still sessions.
    for l in [
        LaunchOptions {
            exit_after: Some(crate::launch::ExitAfter::FirstContent),
            ..LaunchOptions::default()
        },
        LaunchOptions {
            new_instance: true,
            ..LaunchOptions::default()
        },
        LaunchOptions {
            tab: true,
            ..LaunchOptions::default()
        },
    ] {
        assert!(auto(Birth::Launch(&l)), "{l:?}");
    }
    // `--config`, `-o` and a one-off command stay ordinary.
    for l in [
        LaunchOptions {
            config: Some("/tmp/other.toml".into()),
            ..LaunchOptions::default()
        },
        LaunchOptions {
            overrides: vec!["font.size=14".into()],
            ..LaunchOptions::default()
        },
        LaunchOptions {
            command: vec!["htop".into()],
            ..LaunchOptions::default()
        },
    ] {
        assert!(ordinary(Birth::Launch(&l)), "{l:?}");
    }
    // `--session` is used as given: never `auto`.
    let named = LaunchOptions {
        session: Some(SessionWindow {
            session: Some("work".into()),
            ..SessionWindow::default()
        }),
        ..LaunchOptions::default()
    };
    let w = window_birth(&c, &Birth::Launch(&named)).unwrap();
    assert!(!w.auto && !w.new);
    assert_eq!(w.session.as_deref(), Some("work"));
    // Another launch, a new window, a plugin's window.
    assert!(auto(Birth::Ipc {
        profile: None,
        command: false
    }));
    assert!(ordinary(Birth::Ipc {
        profile: None,
        command: true
    }));
    assert!(auto(Birth::NewWindow { profile: None }));
    assert!(auto(Birth::Plugin {
        profile: None,
        command: false
    }));
    assert!(ordinary(Birth::Plugin {
        profile: None,
        command: true
    }));
    // A new tab stays a tab.
    assert!(ordinary(Birth::NewTabFromPlain { profile: None }));
    // A restore, its kept text with it; a layout file's window.
    assert!(auto(Birth::Restore));
    assert!(auto(Birth::Layout));
    // A tab of an ordinary window keeps its programs here; a tab of a
    // session window is a session, the window's own when that one was.
    assert!(ordinary(Birth::TabMove { from_session: None }));
    let t = window_birth(
        &c,
        &Birth::TabMove {
            from_session: Some(true),
        },
    )
    .unwrap();
    assert!(t.auto && !t.new && t.session.is_none());
    let t = window_birth(
        &c,
        &Birth::TabMove {
            from_session: Some(false),
        },
    )
    .unwrap();
    assert!(!t.auto);
    // The name: the profile (else `default_profile`, else "session") and
    // a counter the connector leaves to the service.
    let w = window_birth(
        &c,
        &Birth::NewWindow {
            profile: Some("dev box"),
        },
    )
    .unwrap();
    assert_eq!(w.session.as_deref(), Some("dev-box-"));
}

#[test]
fn a_launch_decides_through_the_same_point() {
    let c = config();
    let r = crate::instance::launch_session(&LaunchOptions::default(), &c).unwrap();
    assert!(r.session.unwrap().auto);
    let one_off = LaunchOptions {
        command: vec!["htop".into()],
        ..LaunchOptions::default()
    };
    assert_eq!(crate::instance::launch_session(&one_off, &c), None);
    // A window the shell builds from a request already decided keeps what
    // was decided: `auto` stays.
    let decided = LaunchOptions {
        session: auto_request().session,
        ..LaunchOptions::default()
    };
    let r = crate::instance::launch_session(&decided, &c).unwrap();
    assert!(r.session.unwrap().auto);
    // New windows are sessions by default; with the default off a launch
    // is an ordinary window.
    let mut off = Config::default();
    off.sessiond.default_persistent = false;
    assert_eq!(
        crate::instance::launch_session(&LaunchOptions::default(), &off),
        None
    );
    assert!(
        crate::instance::launch_session(&LaunchOptions::default(), &Config::default())
            .and_then(|r| r.session)
            .is_some_and(|w| w.auto)
    );
}

#[test]
fn instance_open_tab_still_opens_a_tab_with_the_default_on() {
    let mut c = config();
    c.instance.open = InstanceOpen::Tab;
    let mut i = Instance::new();
    // With no window, the tab is a window, and it is a session.
    let open = crabitty_ipc::OpenWindow::default();
    match i.check_open(&open, &c).unwrap() {
        OpenTarget::NewWindow(r) => assert!(r.session.unwrap().auto),
        t => panic!("{t:?}"),
    }
    let id = i.add_window();
    match i.check_open(&open, &c).unwrap() {
        OpenTarget::Tab(w, r) => {
            assert_eq!(w, id);
            assert!(r.session.is_none() && r.as_tab);
        }
        t => panic!("{t:?}"),
    }
    // A window asked for is a session window; a one-off command is not.
    let window = crabitty_ipc::OpenWindow {
        as_tab: Some(false),
        ..crabitty_ipc::OpenWindow::default()
    };
    match i.check_open(&window, &c).unwrap() {
        OpenTarget::NewWindow(r) => assert!(r.session.unwrap().auto),
        t => panic!("{t:?}"),
    }
    let command = crabitty_ipc::OpenWindow {
        as_tab: Some(false),
        command: vec!["htop".into()],
        ..crabitty_ipc::OpenWindow::default()
    };
    match i.check_open(&command, &c).unwrap() {
        OpenTarget::NewWindow(r) => assert!(r.session.is_none()),
        t => panic!("{t:?}"),
    }
}

#[test]
fn a_new_tab_of_an_ordinary_window_is_a_tab_with_the_default_on() {
    let mut w = local_window(config());
    w.set_pane_spawner(Box::new(|_| Ok(blank())));
    let mut host = TestHost::default();
    w.perform(&mut host, &ActionRef::parse("new_tab").unwrap())
        .unwrap();
    assert_eq!(w.tabs().len(), 2, "a tab of this window");
    assert!(host.windows.is_empty(), "no window asked for");
    // `new_window` asks for a session window.
    w.perform(&mut host, &ActionRef::parse("new_window").unwrap())
        .unwrap();
    let r = host.windows.pop().expect("a window");
    assert!(r.session.unwrap().auto);
}

// ------------------------------------------------------ never a dead window

#[test]
fn an_auto_window_whose_session_cannot_be_made_becomes_ordinary() {
    let link = FakeLink::default();
    let (mut w, mut host, spawned) = window_for(config(), &link, &auto_request());
    let first = w.focused_pane();
    assert!(w.is_session() && w.session_auto());
    link.push(SessionUpdate::Connection(ConnectionState::Closed(
        "the session daemon did not start".into(),
    )));
    w.on_wake(&mut host, Instant::now());
    assert!(!w.is_session(), "an ordinary window");
    assert!(link.detached(), "the link is let go");
    assert!(!host.closed, "the window stays");
    // Its first shell runs, where the request asked.
    let s = spawned.lock().unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!(
        s[0].working_directory.as_deref(),
        Some(std::path::Path::new("/tmp"))
    );
    assert!(s[0].command.is_empty());
    assert_eq!(w.pane_ids(), vec![first]);
    // One notice: why, and that it is not kept.
    let banner = w.banner().expect("a notice").to_owned();
    assert_eq!(banner, fell_back_text("the session daemon did not start"));
    assert!(banner.contains("ordinary window"), "{banner}");
}

#[test]
fn a_service_that_is_too_old_also_gives_an_ordinary_window() {
    let link = FakeLink::default();
    let (mut w, mut host, spawned) = window_for(config(), &link, &auto_request());
    link.push(SessionUpdate::Connection(ConnectionState::Closed(
        older_service_text().into(),
    )));
    w.on_wake(&mut host, Instant::now());
    assert!(!w.is_session());
    assert_eq!(spawned.lock().unwrap().len(), 1);
}

/// Each reason a person can meet has its own plain sentence; the
/// transport's own text shows only for a reason that is none of them.
#[test]
fn the_notice_of_a_window_that_fell_back_says_why_in_plain_words() {
    let ordinary = "This window is an ordinary window: closing it ends its programs.";
    let cases: [(&str, FellBack, &str); 9] = [
        (
            "the session daemon is not running",
            FellBack::NotStarted,
            "The session daemon could not be started.",
        ),
        (
            "the session daemon stopped while starting (exit status: 1): cannot bind",
            FellBack::NotStarted,
            "The session daemon could not be started.",
        ),
        (
            older_service_text(),
            FellBack::Older,
            "The session daemon that is running is older than this window and \
             cannot keep it.",
        ),
        (
            "the session daemon refused: no common protocol version (the \
             session daemon speaks 1 to 1)",
            FellBack::OtherVersion,
            "The session daemon that is running is a different version from this \
             window and cannot keep it.",
        ),
        (
            "the session daemon refused: the saved-state version of the session \
             daemon is newer: update this program",
            FellBack::OtherVersion,
            "The session daemon that is running is a different version from this \
             window and cannot keep it.",
        ),
        (
            "the session daemon refused: not allowed on this transport",
            FellBack::Refused,
            "The session daemon refused to keep this window.",
        ),
        (
            "Forbidden: this connection may not send a window's environment",
            FellBack::Refused,
            "The session daemon refused to keep this window.",
        ),
        (
            "refusing unsafe path /run/user/1000/sessiond",
            FellBack::Unsafe("/run/user/1000/sessiond".into()),
            "The session daemon was not used because /run/user/1000/sessiond is \
             not safe: it must be a folder of your own that other users cannot open.",
        ),
        (
            "connection reset by peer.",
            FellBack::Other("connection reset by peer".into()),
            "The session daemon could not keep this window (connection reset by \
             peer).",
        ),
    ];
    for (why, reason, first) in cases {
        assert_eq!(fell_back_reason(why), reason, "{why}");
        assert_eq!(fell_back_text(why), format!("{first} {ordinary}"), "{why}");
    }
    // A path is shown cleaned: no control character reaches the window.
    let text = fell_back_text("refusing unsafe path /tmp/a\u{1b}[31mb");
    assert!(!text.contains('\u{1b}'), "{text}");
    assert!(text.contains("/tmp/a"), "{text}");
}

/// The sentence of an older service (the client crate's, spelled here: the
/// core does not depend on it).
fn older_service_text() -> &'static str {
    "the session daemon is older and cannot take a window's environment or layout"
}

#[test]
fn a_session_asked_for_by_name_keeps_its_banner() {
    let link = FakeLink::default();
    let (mut w, mut host, spawned) = window_for(config(), &link, &named_request());
    assert!(!w.session_auto());
    assert_eq!(w.session_kept(), Some(Kept::AskedFor));
    link.push(SessionUpdate::Connection(ConnectionState::Closed(
        "no such session".into(),
    )));
    w.on_wake(&mut host, Instant::now());
    assert!(w.is_session(), "it does not become something else");
    assert!(spawned.lock().unwrap().is_empty());
    assert_eq!(w.banner(), Some("Disconnected: no such session"));
}

#[test]
fn an_auto_session_that_was_made_does_not_fall_back_when_its_link_ends() {
    let (mut w, mut host, link) = idle(config());
    link.push(SessionUpdate::Connection(ConnectionState::Closed(
        "the session daemon stopped".into(),
    )));
    w.on_wake(&mut host, Instant::now());
    assert!(w.is_session());
    assert!(!w.fall_back_to_plain(&mut host));
}

#[test]
fn a_restored_window_falls_back_to_the_window_its_record_describes() {
    let (w, _, _) = blank_session_window();
    let record = default_session_record();
    let session = w.layout_session_of(&record).expect("a layout session");
    assert_eq!(session.name.as_deref(), Some("session-3"));
    assert!(session.free_name);
    assert_eq!(session.launches.len(), 1);
    assert_eq!(session.launches[0].cwd.as_deref(), Some(TOP));
    assert_eq!(
        session.launches[0].argv, None,
        "never a command from a record"
    );
    // No connector in these tests: the session cannot be made, and the
    // window becomes the plain window of the record.
    let (mut w, mut host, spawned) = blank_session_window();
    w.open_layout_session(&mut host, session, true, Some(&record));
    assert!(w.is_session() && w.session_auto());
    w.on_wake(&mut host, Instant::now());
    assert!(!w.is_session(), "an ordinary window");
    let s = spawned.lock().unwrap();
    assert_eq!(s.len(), 1, "its one pane");
    assert_eq!(
        s[0].working_directory.as_deref(),
        Some(std::path::Path::new(TOP))
    );
    assert!(
        w.banner()
            .is_some_and(|b| b.contains("not available in this build")),
        "{:?}",
        w.banner()
    );
    // A layout session the person asked for keeps its banner.
    let (mut w, mut host, spawned) = blank_session_window();
    let session = w.layout_session_of(&record).unwrap();
    w.open_layout_session(&mut host, session, false, None);
    w.on_wake(&mut host, Instant::now());
    assert!(w.is_session() && spawned.lock().unwrap().is_empty());
}

#[test]
fn a_restored_window_s_lines_travel_with_its_session_and_come_back_once() {
    use crate::window_restore::NOTE_COMMAND;
    let mut record = default_session_record();
    if let WindowKind::DefaultSession { panes, .. } = &mut record.kind {
        panes[0].custom_program = true;
    }
    let (w, _, _) = blank_session_window();
    let session = w.layout_session_of(&record).expect("a layout session");
    // The line a restored window shows above the prompt goes with the
    // session, as text and colours; there is no kept text in these tests.
    assert!(!session.kept_text);
    assert_eq!(session.preludes.len(), 1);
    let first = String::from_utf8_lossy(&session.preludes[0]).into_owned();
    assert!(first.contains(NOTE_COMMAND), "{first:?}");
    assert_eq!(
        session.launches[0].argv, None,
        "never a command from a record"
    );
    // The session cannot be made here: the ordinary window shows the same
    // line, once.
    let (mut w, mut host, spawned) = blank_session_window();
    w.open_layout_session(&mut host, session, true, Some(&record));
    w.on_wake(&mut host, Instant::now());
    assert!(!w.is_session(), "an ordinary window");
    let s = spawned.lock().unwrap();
    assert_eq!(s.len(), 1);
    assert!(s[0].notes.is_empty(), "{:?}", s[0].notes);
    let shown = String::from_utf8_lossy(&s[0].restored_text).into_owned();
    assert_eq!(shown.matches(NOTE_COMMAND).count(), 1, "{shown:?}");
}

#[test]
fn a_service_too_old_for_kept_text_leaves_the_window_ordinary_without_a_notice() {
    // The client's sentence, spelled here: the core does not depend on it
    // (a test of the GUI crate holds the two together).
    let why = "the session daemon is older and cannot show a restored window's \
               kept text";
    assert!(fell_back_quietly(why));
    assert!(!fell_back_quietly(older_service_text()));
    assert!(!fell_back_quietly("the session daemon is not running"));
}

/// A window built around a placeholder pane, with a recording spawner and
/// no session yet (what a shell builds before a restore).
fn blank_session_window() -> (TerminalWindow, TestHost, Spawned) {
    let c = config();
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .unwrap();
    let surface = SurfaceSize {
        width: 1000,
        height: 700,
        scale: Scale(1.0),
    };
    let pane = TerminalWindow::session_placeholder(&c, "", Arc::new(NoWake));
    let renderer = Renderer::new(fonts, crate::apply::render_options(&c), surface);
    let mut w = TerminalWindow::new(c, pane, renderer);
    w.disable_discovery();
    let spawned: Spawned = Arc::default();
    let seen = spawned.clone();
    w.set_pane_spawner(Box::new(move |req| {
        seen.lock().unwrap().push(req.clone());
        Ok(blank())
    }));
    (w, TestHost::default(), spawned)
}

/// The session of [`default_session_record`]: id 1, made at 1000.
const STAMP: SessionStamp = SessionStamp {
    id: 1,
    created_ms: 1_000,
};

/// The record of a window that was the session "session-3" only because
/// new windows were kept running: one tab of one pane.
/// The folder of the record's pane: the top folder of the system, which
/// exists everywhere (`/`, and `C:\` on Windows, where `/` names no
/// drive and is not absolute).
const TOP: &str = if cfg!(windows) { "C:\\" } else { "/" };

fn default_session_record() -> WindowRecord {
    let mut layout = crate::session::one_pane_layout(80, 24, None);
    layout.name = "default-1".into();
    // A record holds no passing state of a tab.
    for t in &mut layout.tabs {
        t.history.clear();
    }
    WindowRecord::new(
        WindowKind::DefaultSession {
            session: "session-3".into(),
            stamp: Some(STAMP),
            name: "default-1".into(),
            layout,
            panes: vec![PaneRecord {
                pane: 1,
                profile: None,
                folder: Some(TOP.into()),
                custom_program: false,
            }],
        },
        80,
        24,
    )
}

// ------------------------------------------------------ the last shell

fn ended_with(
    on_exit: OnExit,
    code: Option<i32>,
    request: &WindowRequest,
) -> (TerminalWindow, TestHost) {
    let mut c = config();
    c.shell.on_exit = on_exit;
    let (mut w, mut host, link) = shown(c, request, Some(false));
    link.push(SessionUpdate::Ended { code });
    w.on_wake(&mut host, Instant::now());
    (w, host)
}

#[test]
fn the_last_shell_exiting_closes_an_auto_window_under_close() {
    for code in [Some(0), Some(1), None] {
        let (w, host) = ended_with(OnExit::Close, code, &auto_request());
        assert!(host.closed, "{code:?}");
        assert_eq!(w.session_held(), None);
    }
}

#[test]
fn the_last_shell_exiting_holds_an_auto_window_under_hold() {
    let (w, host) = ended_with(OnExit::Hold, Some(0), &auto_request());
    assert!(!host.closed);
    assert_eq!(
        w.session_held(),
        Some(Some(crabitty_pty::ExitStatus {
            code: Some(0),
            signal: None
        }))
    );
    // The exit shows on the pane, not "The session ended".
    assert_eq!(
        w.banner(),
        Some("The program exited with code 0. Press a key to close.")
    );
    let focused = w.focused_pane();
    assert_eq!(
        w.panes[&focused].exit_banner.as_deref(),
        Some("The program exited with code 0. Press a key to close.")
    );
}

#[test]
fn hold_on_error_closes_only_on_code_zero() {
    let (_, host) = ended_with(OnExit::HoldOnError, Some(0), &auto_request());
    assert!(host.closed);
    for code in [Some(2), None] {
        let (w, host) = ended_with(OnExit::HoldOnError, code, &auto_request());
        assert!(!host.closed, "{code:?}");
        assert!(w.session_held().is_some(), "{code:?}");
    }
}

#[test]
fn a_session_asked_for_keeps_the_session_ended_message() {
    let (w, host) = ended_with(OnExit::Close, Some(0), &named_request());
    assert!(!host.closed);
    assert_eq!(w.session_held(), None);
    assert_eq!(
        w.banner(),
        Some("The session ended (exit code 0). Close the window.")
    );
}

// ------------------------------------------------------ closing while idle

#[test]
fn end_ends_an_idle_auto_session_without_a_question() {
    // A person who set `on_idle_close = "end"` keeps it: broken, the window
    // would ask or let the idle session run on.
    let (mut w, mut host, link) = idle(on_idle(OnIdleClose::End));
    assert!(w.session_auto());
    assert!(
        !w.close_requested(&mut host),
        "it closes once the session ended"
    );
    assert!(host.asked.is_empty());
    assert!(told_to_end(&link));
    link.push(SessionUpdate::Ended { code: Some(0) });
    w.on_wake(&mut host, Instant::now());
    assert!(host.closed);
}

#[test]
fn by_default_an_idle_auto_session_asks() {
    // The default is to ask: broken, closing a window where nothing runs
    // would end (or keep) its session without a word.
    assert_eq!(Config::default().sessions.on_idle_close, OnIdleClose::Ask);
    let (mut w, mut host, link) = idle(config());
    assert!(w.session_auto());
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1);
    assert_eq!(host.asked[0].1.close_all.as_deref(), Some("Close all"));
    assert!(!told_to_end(&link) && !link.detached());
}

#[test]
fn keep_lets_go_of_an_idle_auto_session() {
    let (mut w, mut host, link) = idle(on_idle(OnIdleClose::Keep));
    let_go(&mut w, &mut host, &link);
}

// ------------------------------------- the program closes an unused window

#[test]
fn an_unused_window_the_program_closes_ends_its_own_session_unasked() {
    // Broken, the first window of a start would stay on screen with the
    // close question once the windows that were brought back were up, or
    // go and leave an empty session behind.
    let (mut w, mut host, link) = idle(config());
    w.close_unused(&mut host);
    assert!(host.asked.is_empty() && host.confirms.is_empty());
    assert!(told_to_end(&link));
    assert!(!host.closed, "it closes once the session ended");
    link.push(SessionUpdate::Ended { code: Some(0) });
    w.on_wake(&mut host, Instant::now());
    assert!(host.closed);
}

#[test]
fn an_unused_window_on_a_session_asked_for_lets_go_of_it() {
    // Broken, a session the person attached to by name would be ended
    // because its window was the one a start closes again.
    let (mut w, mut host, link) = shown(config(), &named_request(), Some(false));
    w.close_unused(&mut host);
    assert!(host.asked.is_empty());
    assert!(host.closed && link.detached() && !told_to_end(&link));
}

#[test]
fn an_unused_window_never_ends_a_session_someone_else_is_attached_to() {
    let (mut w, mut host, link) = idle(config());
    let other = RosterMember {
        client: 2,
        me: false,
        label: "phone".into(),
        who: RosterWho::Device,
        ..me()
    };
    link.push(SessionUpdate::Roster(vec![me(), other]));
    w.on_wake(&mut host, Instant::now());
    w.close_unused(&mut host);
    assert!(host.asked.is_empty());
    assert!(host.closed && link.detached() && !told_to_end(&link));
}

#[test]
fn an_unused_window_waits_for_its_session_to_be_attached_and_ends_it() {
    // Broken, a window closed while its new session was still being
    // attached would leave that session behind, empty.
    let connecting = |link: &FakeLink, state: ConnectionState| {
        link.with(|s| {
            s.info = Some(super::super::session_tests::info(
                Role::ReadWrite,
                crate::session::ViewMode::Follow,
                state,
            ));
        });
    };
    let link = FakeLink::default();
    connecting(&link, ConnectionState::Connecting);
    let (mut w, mut host, _) = window_for(config(), &link, &auto_request());
    w.on_wake(&mut host, Instant::now());
    assert!(w.untouched());
    w.close_unused(&mut host);
    assert!(!host.closed && !link.detached() && !told_to_end(&link));
    // Attached, its tabs not known yet: it still waits.
    connecting(&link, ConnectionState::Connected { screen_mode: false });
    w.on_wake(&mut host, Instant::now());
    assert!(!host.closed && !told_to_end(&link));
    let (l, fx) = SessionLayout::start(
        Launch {
            profile: None,
            cwd: None,
            argv: None,
        },
        80,
        24,
    );
    let Effect::Spawn { pane, .. } = fx else {
        panic!("a spawn")
    };
    link.push(layout("session-1", l, 1, vec![fact(pane, Some(false))]));
    w.on_wake(&mut host, Instant::now());
    assert!(told_to_end(&link) && host.asked.is_empty());
    link.push(SessionUpdate::Ended { code: Some(0) });
    w.on_wake(&mut host, Instant::now());
    assert!(host.closed);
}

#[test]
fn an_unused_plain_window_closes_at_once() {
    let mut c = Config::default();
    c.window.padding = 0;
    let mut w = local_window(c);
    let mut host = TestHost::default();
    w.close_unused(&mut host);
    assert!(host.closed && host.asked.is_empty() && host.confirms.is_empty());
}

#[test]
fn ask_asks_the_question_of_a_busy_window_with_its_two_answers() {
    let (mut w, mut host, link) = idle(on_idle(OnIdleClose::Ask));
    assert!(!w.close_requested(&mut host));
    let (_, p) = host.asked.last().expect("a question");
    assert_eq!(p.detach, "Detach");
    assert_eq!(p.close, "Close");
    assert!(!told_to_end(&link) && !link.detached());
}

#[test]
fn a_session_attached_to_by_name_is_never_ended_this_way() {
    // Broken, a session the person asked for by name would be ended by an
    // idle rule; it is asked about instead.
    let (mut w, mut host, link) = shown(on_idle(OnIdleClose::End), &named_request(), Some(false));
    assert_eq!(w.session_kept(), Some(Kept::AskedFor));
    asked_not_ended(&mut w, &mut host, &link);
}

#[test]
fn a_renamed_session_is_never_ended_this_way() {
    // Broken, a session the person renamed would be ended by an idle rule.
    let (mut w, mut host, link) = idle(on_idle(OnIdleClose::End));
    let (l, a, b) = split_layout();
    link.push(layout(
        "mine",
        l,
        2,
        vec![fact(a, Some(false)), fact(b, Some(false))],
    ));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.session_kept(), Some(Kept::Renamed));
    asked_not_ended(&mut w, &mut host, &link);
}

#[test]
fn a_session_detached_by_hand_is_recorded_as_the_persons() {
    let (mut w, mut host, link) = idle(on_idle(OnIdleClose::End));
    w.perform(&mut host, &ActionRef::parse("session_detach").unwrap())
        .unwrap();
    assert_eq!(w.session_kept(), Some(Kept::Detached));
    assert!(host.closed && link.detached() && !told_to_end(&link));
    // The Detach answer of the question is the person's too.
    let (mut w, mut host, _) = idle(on_idle(OnIdleClose::Ask));
    w.close_requested(&mut host);
    let id = host.asked.last().unwrap().0;
    w.answer_close(
        &mut host,
        id,
        crate::CloseAnswer {
            choice: crate::CloseChoice::Detach,
            remember: false,
            name: None,
        },
    );
    assert_eq!(w.session_kept(), Some(Kept::Detached));
}

#[test]
fn a_session_another_client_is_attached_to_is_never_ended_this_way() {
    // Broken, a session someone else uses would be ended by an idle rule.
    let (mut w, mut host, link) = idle(on_idle(OnIdleClose::End));
    let other = RosterMember {
        client: 2,
        me: false,
        label: "phone".into(),
        who: RosterWho::Device,
        ..me()
    };
    link.push(SessionUpdate::Roster(vec![me(), other]));
    w.on_wake(&mut host, Instant::now());
    asked_not_ended(&mut w, &mut host, &link);
}

#[test]
fn a_session_a_program_controls_is_never_ended_this_way() {
    // Broken, a session a program drives would be ended by an idle rule.
    let (mut w, mut host, link) = idle(on_idle(OnIdleClose::End));
    link.push(SessionUpdate::Controls(vec![program()]));
    w.on_wake(&mut host, Instant::now());
    asked_not_ended(&mut w, &mut host, &link);
}

#[test]
fn before_the_first_list_of_who_is_attached_nothing_is_ended() {
    // Broken, a session would be ended before the window knows who else
    // is attached to it.
    let link = FakeLink::default();
    let (mut w, mut host, _) = window_for(on_idle(OnIdleClose::End), &link, &auto_request());
    let (l, a, b) = split_layout();
    link.push(layout(
        "session-1",
        l,
        1,
        vec![fact(a, Some(false)), fact(b, Some(false))],
    ));
    w.on_wake(&mut host, Instant::now());
    host.close_dialog = true;
    asked_not_ended(&mut w, &mut host, &link);
}

#[test]
fn when_something_runs_on_close_decides_as_before() {
    // `ask`: the question.
    let (mut w, mut host, link) = shown(on_idle(OnIdleClose::End), &auto_request(), Some(true));
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1);
    assert!(!told_to_end(&link));
    // `detach`: let go, whatever on_idle_close says.
    let mut c = on_idle(OnIdleClose::End);
    c.sessions.on_close = OnClose::Detach;
    let (mut w, mut host, link) = shown(c, &auto_request(), Some(true));
    let_go(&mut w, &mut host, &link);
    // `close`: ended.
    let mut c = on_idle(OnIdleClose::Keep);
    c.sessions.on_close = OnClose::Close;
    let (mut w, mut host, link) = shown(c, &auto_request(), Some(true));
    assert!(!w.close_requested(&mut host));
    assert!(told_to_end(&link));
}

#[test]
fn when_it_is_not_known_whether_something_runs_on_close_decides_as_before() {
    let (mut w, mut host, link) = shown(on_idle(OnIdleClose::End), &auto_request(), None);
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1, "asked, as before");
    assert!(!told_to_end(&link));
}

#[test]
fn confirm_close_always_still_asks_in_an_idle_auto_window() {
    let mut c = on_idle(OnIdleClose::End);
    c.tabs.confirm_close = ConfirmClose::Always;
    let (mut w, mut host, link) = idle(c);
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1);
    assert!(!told_to_end(&link));
}

#[test]
fn quitting_names_an_idle_auto_window_as_one_where_nothing_runs() {
    let (w, _, _) = idle(on_idle(OnIdleClose::End));
    let (busy, _, _) = shown(on_idle(OnIdleClose::End), &auto_request(), Some(true));
    let plan = quit_plan(&[w.close_state(), busy.close_state()]);
    let QuitPlan::Ask(p) = plan else {
        panic!("{plan:?}")
    };
    assert!(
        p.detail
            .ends_with(" Nothing runs in the other window: it closes."),
        "{}",
        p.detail
    );
    // Alone, nothing is asked.
    let (w, _, _) = idle(on_idle(OnIdleClose::End));
    assert_eq!(quit_plan(&[w.close_state()]), QuitPlan::Close);
}

// ------------------------------------------------------ a tab leaves

/// A window showing a session of two tabs.
fn two_tabs(request: &WindowRequest) -> (TerminalWindow, TestHost, FakeLink) {
    let link = FakeLink::default();
    let (mut w, mut host, _) = window_for(config(), &link, request);
    let (mut l, _) = SessionLayout::start(
        Launch {
            profile: None,
            cwd: None,
            argv: None,
        },
        80,
        24,
    );
    let running = |_: PaneId| None;
    let jobs = |_: PaneId| None;
    let ctx = IntentCtx {
        cols: 80,
        rows: 24,
        now_ms: 0,
        program_running: &running,
        jobs: &jobs,
    };
    let fx = l
        .apply(
            &Intent::NewTab(Launch {
                profile: None,
                cwd: None,
                argv: None,
            }),
            &ctx,
        )
        .expect("a tab");
    assert!(fx.iter().any(|e| matches!(e, Effect::Spawn { .. })));
    link.push(layout("session-1", l, 1, Vec::new()));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.tabs().len(), 2);
    (w, host, link)
}

#[test]
fn a_tab_of_a_session_window_leaves_for_a_new_window_of_its_own_session() {
    let (mut w, mut host, link) = two_tabs(&auto_request());
    let tab = w.active_tab();
    w.perform(
        &mut host,
        &ActionRef::parse("move_tab_to_new_window").unwrap(),
    )
    .unwrap();
    assert_eq!(link.with(|s| s.breaks.clone()), vec![tab]);
    // Named as a new window's session is, never left to the service's
    // bare counter.
    assert_eq!(link.with(|s| s.break_stems.clone()), vec!["session"]);
    assert!(host.windows.is_empty(), "not before the service answers");
    link.push(SessionUpdate::TabBroken {
        tab,
        result: Ok(BrokenTab {
            session: crabitty_session_proto::ids::SessionId(42),
            name: "session-4".into(),
        }),
    });
    w.on_wake(&mut host, Instant::now());
    let r = host.windows.pop().expect("a new window");
    let s = r.session.expect("a session window");
    assert_eq!(s.session.as_deref(), Some("$42"));
    assert!(!s.new && s.auto && s.host.is_none());
    // From a session the person asked for, the new one is not `auto`.
    let (mut w, mut host, link) = two_tabs(&named_request());
    let tab = w.active_tab();
    w.perform(
        &mut host,
        &ActionRef::parse("move_tab_to_new_window").unwrap(),
    )
    .unwrap();
    link.push(SessionUpdate::TabBroken {
        tab,
        result: Ok(BrokenTab {
            session: crabitty_session_proto::ids::SessionId(43),
            name: "x".into(),
        }),
    });
    w.on_wake(&mut host, Instant::now());
    assert!(!host.windows.pop().unwrap().session.unwrap().auto);
}

#[test]
fn a_tab_that_cannot_leave_says_why() {
    // The service refuses.
    let (mut w, mut host, link) = two_tabs(&auto_request());
    let tab = w.active_tab();
    w.perform(
        &mut host,
        &ActionRef::parse("move_tab_to_new_window").unwrap(),
    )
    .unwrap();
    link.push(SessionUpdate::TabBroken {
        tab,
        result: Err("the session has reached its limit.".into()),
    });
    w.on_wake(&mut host, Instant::now());
    assert!(host.windows.is_empty());
    assert_eq!(
        w.banner(),
        Some("The tab could not move to a new window: the session has reached its limit.")
    );
    // A link that cannot ask (an older service): today's sentence.
    let (mut w, mut host, link) = two_tabs(&auto_request());
    link.with(|s| s.no_break = true);
    let tab = w.active_tab();
    assert_eq!(
        w.move_tab_out_of_session(&mut host, tab),
        Err(crate::action::ActionError::Unavailable(
            SESSION_TAB_MOVE_REFUSED
        ))
    );
    // One tab: nothing leaves.
    let (mut w, mut host, link) = idle(config());
    let tab = w.active_tab();
    assert_eq!(
        w.move_tab_out_of_session(&mut host, tab),
        Err(crate::action::ActionError::Unavailable(
            "the window has one tab"
        ))
    );
    assert!(link.with(|s| s.breaks.is_empty()));
}

// ------------------------------------------------------ records

#[test]
fn an_auto_window_is_recorded_as_one_and_a_named_one_as_a_session() {
    let (mut w, mut host, link) = idle(config());
    match w.registry_snapshot().kind {
        SnapshotKind::DefaultSession {
            session,
            stamp,
            name,
            ..
        } => {
            assert_eq!(session, "session-1");
            assert_eq!(name, w.window_name());
            assert_eq!(stamp, None, "not known before the link says it");
        }
        k => panic!("{k:?}"),
    }
    // Once the link knows the session's id and time, the record has them.
    link.with(|s| s.made = Some(STAMP));
    w.on_wake(&mut host, Instant::now());
    assert!(matches!(
        w.registry_snapshot().kind,
        SnapshotKind::DefaultSession {
            stamp: Some(STAMP),
            ..
        }
    ));
    let (w, _, _) = shown(config(), &named_request(), Some(false));
    assert!(matches!(
        w.registry_snapshot().kind,
        SnapshotKind::Session { .. }
    ));
}

/// The record's enum keeps the place of every older variant: a record
/// written before the new one reads as it did.
#[test]
fn the_new_record_variant_is_the_last_and_older_ones_keep_their_bytes() {
    let tag = |k: WindowKind| postcard::to_allocvec(&k).unwrap()[0];
    let record = default_session_record();
    let WindowKind::DefaultSession { layout, panes, .. } = record.kind.clone() else {
        unreachable!()
    };
    assert_eq!(
        tag(WindowKind::Plain {
            name: "default-1".into(),
            layout: layout.clone(),
            panes: panes.clone(),
        }),
        0
    );
    assert_eq!(
        tag(WindowKind::Session {
            name: "w".into(),
            read_only: false,
            independent: false,
        }),
        1
    );
    assert_eq!(
        tag(WindowKind::Remote {
            host: "h".into(),
            name: "w".into(),
        }),
        2
    );
    assert_eq!(tag(WindowKind::Tmux { name: "w".into() }), 3);
    assert_eq!(tag(record.kind.clone()), 4);
    // The new variant's own bytes, pinned: its tag, the session's name,
    // then the stamp (present: id 1, made at 1000 ms) before the window's
    // name. A change here is a change of the record's format.
    let bytes = postcard::to_allocvec(&record.kind).unwrap();
    let mut want = vec![4u8, 9];
    want.extend_from_slice(b"session-3");
    want.extend_from_slice(&[1, 1, 0xE8, 0x07, 9]);
    want.extend_from_slice(b"default-1");
    assert_eq!(&bytes[..want.len()], &want[..], "{bytes:02x?}");
    // Without a stamp: one byte, none.
    let mut unstamped = record.kind.clone();
    if let WindowKind::DefaultSession { stamp, .. } = &mut unstamped {
        *stamp = None;
    }
    let bytes = postcard::to_allocvec(&unstamped).unwrap();
    assert_eq!(
        &bytes[..13],
        &[&[4u8, 9][..], b"session-3", &[0, 9]].concat()[..]
    );
    // A whole document with every kind round-trips; the format version
    // stays.
    let mut doc = Document {
        instance: InstanceId([7; 16]),
        written_ms: 1,
        adopted: Vec::new(),
        attempts: 0,
        windows: vec![
            WindowRecord::new(
                WindowKind::Plain {
                    name: "default-1".into(),
                    layout,
                    panes,
                },
                80,
                24,
            ),
            record.clone(),
        ],
        quit: false,
    };
    if let WindowKind::DefaultSession { name, layout, .. } = &mut doc.windows[1].kind {
        "default-2".clone_into(name);
        "default-2".clone_into(&mut layout.name);
    }
    let bytes = encode(&doc).expect("encodes");
    assert_eq!(decode(&bytes), Ok(doc.clone()));
    assert_eq!(
        &bytes[8..12],
        &crate::window_registry::VERSION.to_le_bytes()
    );
    assert_eq!(crate::window_registry::VERSION, 3);
    // A session name outside the rule is refused.
    if let WindowKind::DefaultSession { session, .. } = &mut doc.windows[1].kind {
        "bad name".clone_into(session);
    }
    assert!(encode(&doc).is_err());
}

#[test]
fn a_restore_attaches_to_a_living_session_and_builds_the_window_when_it_is_gone() {
    use crate::window_restore::{Plan, Run, Step};
    let plan = Plan {
        windows: vec![default_session_record()],
        found: 1,
        ..Plan::default()
    };
    let info = session_info;
    let mut run = Run::new(plan.clone(), crabitty_config::model::Resurrect::default());
    assert!(matches!(run.step(), Step::ListSessions));
    run.sessions_listed(Ok(vec![info("session-3")]));
    match run.step() {
        // Reached by its id alone.
        Step::Session { name, .. } => assert_eq!(name, "$1"),
        s => panic!("{s:?}"),
    }
    let mut run = Run::new(plan.clone(), crabitty_config::model::Resurrect::default());
    assert!(matches!(run.step(), Step::ListSessions));
    run.sessions_listed(Ok(vec![info("other")]));
    assert!(matches!(run.step(), Step::Plain(_)));
    let mut run = Run::new(plan, crabitty_config::model::Resurrect::default());
    assert!(matches!(run.step(), Step::ListSessions));
    run.sessions_listed(Err("not running".into()));
    assert!(matches!(run.step(), Step::Plain(_)));
}

#[test]
fn a_default_session_record_rebuilds_as_a_plain_window_when_asked() {
    let (mut w, mut host, spawned) = blank_session_window();
    assert!(w.restore_plain(&mut host, &default_session_record()));
    assert_eq!(spawned.lock().unwrap().len(), 1);
    assert!(!w.is_session());
}

#[test]
fn one_pane_layout_is_a_valid_document() {
    let d = crate::session::one_pane_layout(0, 9999, Some("work".into()));
    assert_eq!((d.cols, d.rows), (1, 4096));
    d.validate(&crabitty_session_proto::Limits::default())
        .expect("valid");
    assert_eq!(d.panes[0].profile.as_deref(), Some("work"));
}

#[test]
fn a_fresh_window_size_is_used_for_the_fallback_pane() {
    let link = FakeLink::default();
    let (mut w, mut host, spawned) = window_for(config(), &link, &auto_request());
    link.push(SessionUpdate::Connection(ConnectionState::Closed(
        "x".into(),
    )));
    w.on_wake(&mut host, Instant::now());
    let s = spawned.lock().unwrap();
    let WinSize { cols, rows, .. } = s[0].size;
    assert!(cols > 1 && rows > 1, "{cols}x{rows}");
}

// ------------------------------------------------ a restore of its own

/// What a restored window asks for to attach to its own living session.
fn own_request() -> WindowRequest {
    let session = window_birth(
        &Config::default(),
        &Birth::RestoreOwn {
            session: "session-3",
        },
    );
    WindowRequest {
        session,
        ..WindowRequest::default()
    }
}

#[test]
fn a_restored_window_attaches_to_its_own_session_as_its_own() {
    // Whatever the default says now: the record says it was the window's.
    let w = own_request().session.unwrap();
    assert!(w.auto && !w.new);
    assert_eq!(w.session.as_deref(), Some("session-3"));
    // The restore says which step that is.
    use crate::window_restore::{Plan, Run};
    let plan = Plan {
        windows: vec![default_session_record()],
        found: 1,
        ..Plan::default()
    };
    let mut run = Run::new(plan, crabitty_config::model::Resurrect::default());
    run.step();
    run.sessions_listed(Ok(vec![session_info("session-3")]));
    let step = run.step();
    assert!(step.own_session(), "{step:?}");
    // A window that showed a session by name is not its own.
    let named = WindowRecord::new(
        WindowKind::Session {
            name: "work".into(),
            read_only: false,
            independent: false,
        },
        80,
        24,
    );
    let plan = Plan {
        windows: vec![named],
        found: 1,
        ..Plan::default()
    };
    let mut run = Run::new(plan, crabitty_config::model::Resurrect::default());
    run.step();
    run.sessions_listed(Ok(vec![session_info("work")]));
    let step = run.step();
    assert!(!step.own_session(), "{step:?}");
}

#[test]
fn closing_a_restored_window_of_its_own_session_while_idle_ends_it() {
    let mut c = on_idle(OnIdleClose::End);
    c.sessiond.default_persistent = false;
    let (mut w, mut host, link) = shown(c, &own_request(), Some(false));
    assert!(w.session_auto());
    assert!(!w.close_requested(&mut host));
    assert!(told_to_end(&link));
}

#[test]
fn a_restored_window_whose_own_session_cannot_be_reached_becomes_its_record() {
    // No connector in these tests: the attach fails before any layout.
    let (mut w, mut host, spawned) = blank_session_window();
    w.open_restored_session(&mut host, &own_request(), &default_session_record());
    assert!(w.is_session() && w.session_auto());
    w.on_wake(&mut host, Instant::now());
    assert!(!w.is_session(), "the plain window of its record");
    let s = spawned.lock().unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!(
        s[0].working_directory.as_deref(),
        Some(std::path::Path::new(TOP))
    );
    assert!(w.banner().is_some_and(|b| b.contains("ordinary window")));
}

#[test]
fn a_tab_moved_out_whose_session_cannot_be_reached_keeps_its_banner() {
    // What `tab_broken` asks for: the session exists, its programs run.
    let mut session = window_birth(
        &config(),
        &Birth::TabMove {
            from_session: Some(true),
        },
    )
    .unwrap();
    session.session = Some("$42".into());
    session.new = false;
    let request = WindowRequest {
        session: Some(session),
        ..WindowRequest::default()
    };
    let link = FakeLink::default();
    let (mut w, mut host, spawned) = window_for(config(), &link, &request);
    assert!(w.session_auto());
    link.push(SessionUpdate::Connection(ConnectionState::Closed(
        "the session daemon stopped".into(),
    )));
    w.on_wake(&mut host, Instant::now());
    assert!(w.is_session(), "it stays the session's window");
    assert!(spawned.lock().unwrap().is_empty(), "no shell started");
    assert!(
        !link.detached() && !told_to_end(&link),
        "the session is untouched"
    );
    assert_eq!(w.banner(), Some("Disconnected: the session daemon stopped"));
}

// ------------------------------------- only the session that was its own

/// The step a restore of [`default_session_record`] (or `record`) takes
/// for `list` under `resurrect`.
fn step_for(
    record: WindowRecord,
    list: Vec<crate::session::SessionInfo>,
    resurrect: crabitty_config::remote::Resurrect,
) -> crate::window_restore::Step {
    use crate::window_restore::{Plan, Run, Step};
    let plan = Plan {
        windows: vec![record],
        found: 1,
        ..Plan::default()
    };
    let mut run = Run::new(plan, resurrect);
    assert!(matches!(run.step(), Step::ListSessions));
    run.sessions_listed(Ok(list));
    run.step()
}

/// Closing a window of its own session while idle ends that session, so a
/// restore attaches a record's window only to the session with the
/// record's name, id and time of making. Every other session of that name
/// (a new one after a restart of the service, another window's, a
/// program's) gets the window built again from its record instead.
#[test]
fn a_restore_attaches_only_the_session_with_the_records_name_id_and_time() {
    use crate::window_restore::Step;
    use crabitty_config::remote::Resurrect;
    let attached = |step: &Step| match step {
        Step::Session { name, .. } if step.own_session() => Some(name.clone()),
        _ => None,
    };
    let with = |f: &dyn Fn(&mut crate::session::SessionInfo)| {
        let mut i = session_info("session-3");
        f(&mut i);
        i
    };
    // The session itself: attached, by its id.
    let step = step_for(
        default_session_record(),
        vec![session_info("session-3")],
        Resurrect::Shells,
    );
    assert_eq!(attached(&step).as_deref(), Some("$1"));
    // The same name with another id: built again.
    let other_id = with(&|i| i.id = crabitty_session_proto::ids::SessionId(2));
    let step = step_for(
        default_session_record(),
        vec![other_id.clone()],
        Resurrect::Shells,
    );
    assert!(matches!(step, Step::Plain(_)), "another id: {step:?}");
    // The same name and id, made at another time (the service was
    // restarted and counted from the same start): built again.
    let other_time = with(&|i| i.created_ms = 2_000);
    let step = step_for(
        default_session_record(),
        vec![other_time],
        Resurrect::Shells,
    );
    assert!(matches!(step, Step::Plain(_)), "another time: {step:?}");
    // The same id and time under another name: built again.
    let step = step_for(
        default_session_record(),
        vec![session_info("session-9")],
        Resurrect::Shells,
    );
    assert!(matches!(step, Step::Plain(_)), "another name: {step:?}");
    // A record without the stamp is never attached, even to the session
    // that matches by name, id and time.
    let mut unstamped = default_session_record();
    if let WindowKind::DefaultSession { stamp, .. } = &mut unstamped.kind {
        *stamp = None;
    }
    let step = step_for(
        unstamped,
        vec![session_info("session-3")],
        Resurrect::Shells,
    );
    assert!(matches!(step, Step::Plain(_)), "no stamp: {step:?}");
    // A tmux session never.
    let tmux = with(&|i| i.tmux = true);
    let step = step_for(default_session_record(), vec![tmux], Resurrect::Shells);
    assert!(matches!(step, Step::Plain(_)), "tmux: {step:?}");
    // A stranger of the same name listed first does not hide the own one.
    let step = step_for(
        default_session_record(),
        vec![other_id, session_info("session-3")],
        Resurrect::Shells,
    );
    assert_eq!(attached(&step).as_deref(), Some("$1"));
    // Saved (dormant): attached only where an attach brings it back.
    let saved = with(&|i| i.dormant = true);
    let step = step_for(
        default_session_record(),
        vec![saved.clone()],
        Resurrect::Shells,
    );
    assert_eq!(attached(&step).as_deref(), Some("$1"));
    for r in [Resurrect::Ask, Resurrect::Never] {
        let step = step_for(default_session_record(), vec![saved.clone()], r);
        assert!(matches!(step, Step::Plain(_)), "{r:?}: {step:?}");
    }
}

#[test]
fn own_session_wants_the_stamp_and_every_part_of_it() {
    use crate::window_restore::own_session;
    use crabitty_config::remote::Resurrect;
    let list = vec![session_info("session-3")];
    let r = Resurrect::Shells;
    assert_eq!(own_session("session-3", Some(&STAMP), &list, r), Some(1));
    assert_eq!(own_session("session-3", None, &list, r), None);
    let other_id = SessionStamp { id: 2, ..STAMP };
    assert_eq!(own_session("session-3", Some(&other_id), &list, r), None);
    let other_time = SessionStamp {
        created_ms: 999,
        ..STAMP
    };
    assert_eq!(own_session("session-3", Some(&other_time), &list, r), None);
    assert_eq!(own_session("session-4", Some(&STAMP), &list, r), None);
    assert_eq!(own_session("session-3", Some(&STAMP), &[], r), None);
}

/// A restored window attached to its own session again: closed idle, the
/// session ends when the link says it is the record's session, and is
/// only let go when the link says it is another or the record had no
/// stamp.
#[test]
fn a_restored_window_never_ends_a_session_that_is_not_the_records() {
    let config = || {
        let mut c = on_idle(OnIdleClose::End);
        c.sessiond.default_persistent = false;
        c
    };
    // The record's own session: ended.
    let (mut w, mut host, link) = shown(config(), &own_request(), Some(false));
    w.restored_from(&default_session_record());
    link.with(|s| s.made = Some(STAMP));
    w.on_wake(&mut host, Instant::now());
    assert!(w.session_auto());
    assert!(!w.close_requested(&mut host));
    assert!(told_to_end(&link));
    // Another session (another id, or another time): let go.
    for other in [
        SessionStamp { id: 2, ..STAMP },
        SessionStamp {
            created_ms: 2_000,
            ..STAMP
        },
    ] {
        let (mut w, mut host, link) = shown(config(), &own_request(), Some(false));
        w.restored_from(&default_session_record());
        link.with(|s| s.made = Some(other));
        w.on_wake(&mut host, Instant::now());
        assert!(!w.session_auto(), "{other:?}");
        assert_eq!(w.session_kept(), Some(Kept::Stranger));
        asked_not_ended(&mut w, &mut host, &link);
    }
    // The link said it before the window learned what to expect: the same.
    let (mut w, mut host, link) = shown(config(), &own_request(), Some(false));
    link.with(|s| s.made = Some(SessionStamp { id: 2, ..STAMP }));
    w.on_wake(&mut host, Instant::now());
    w.restored_from(&default_session_record());
    assert_eq!(w.session_kept(), Some(Kept::Stranger));
    asked_not_ended(&mut w, &mut host, &link);
    // A record without its stamp: never the window's own.
    let mut unstamped = default_session_record();
    if let WindowKind::DefaultSession { stamp, .. } = &mut unstamped.kind {
        *stamp = None;
    }
    let (mut w, mut host, link) = shown(config(), &own_request(), Some(false));
    w.restored_from(&unstamped);
    assert_eq!(w.session_kept(), Some(Kept::Stranger));
    asked_not_ended(&mut w, &mut host, &link);
}

fn session_info(name: &str) -> crate::session::SessionInfo {
    crate::session::SessionInfo {
        id: crabitty_session_proto::ids::SessionId(1),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        clients: 0,
        created_ms: 1_000,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

// ------------------------------------------------ folders in the record

/// The focused pane of an `auto` window whose mirror was fed `feed`, and
/// the link of that window.
fn fed(feed: &str) -> (TerminalWindow, FakeLink, PaneId) {
    let (mut w, mut host, link) = idle(config());
    let p = w.focused_pane();
    let mirror = TerminalWindow::session_placeholder(&Config::default(), feed, Arc::new(NoWake));
    link.push(SessionUpdate::PaneAdded {
        pane: p,
        handle: Box::new(mirror),
    });
    w.on_wake(&mut host, Instant::now());
    w.on_wake(&mut host, Instant::now());
    (w, link, p)
}

/// The record's entry for pane `p` of `w`.
fn pane_entry(w: &TerminalWindow, p: PaneId) -> crate::window_registry::PaneSnapshot {
    match w.registry_snapshot().kind {
        SnapshotKind::DefaultSession { panes, .. } => panes
            .into_iter()
            .find(|x| x.pane == p.0)
            .expect("the pane is recorded"),
        k => panic!("{k:?}"),
    }
}

/// The folder an `auto` window records for its focused pane, whose mirror
/// was fed `feed`: what the program reported.
fn recorded_folder(feed: &str) -> Option<String> {
    let (w, _, p) = fed(feed);
    pane_entry(&w, p).reported
}

#[test]
fn a_session_pane_that_reported_its_folder_is_recorded_with_it() {
    let host = super::super::actions::local_host_name().unwrap_or_default();
    // A shell on Windows reports a drive as `/C:/tmp`, the folder `C:/tmp`.
    let (path, folder) = if cfg!(windows) {
        ("/C:/tmp", "C:/tmp")
    } else {
        ("/tmp", "/tmp")
    };
    let osc7 = format!("\u{1b}]7;file://{host}{path}\u{7}");
    assert_eq!(recorded_folder(&osc7).as_deref(), Some(folder));
}

#[test]
fn a_session_pane_that_reported_no_folder_is_recorded_with_the_services() {
    // The program runs in the service and reported nothing (no shell
    // integration): the folder comes from the service, through the link,
    // read when the record is written.
    let (w, link, p) = fed("plain output\r\n");
    link.with(|s| s.folders.insert(p, "/srv/project".into()));
    let entry = pane_entry(&w, p);
    assert_eq!(entry.reported, None);
    assert_eq!(entry.probe.read(), Some("/srv/project".into()));
    // The program moved: the next write reads the new folder.
    link.with(|s| s.folders.insert(p, "/srv/project/src".into()));
    assert_eq!(entry.probe.read(), Some("/srv/project/src".into()));
    // The service knows none: the recorder falls back to the report.
    link.with(|s| s.folders.clear());
    assert_eq!(pane_entry(&w, p).probe.read(), None);
}

#[test]
fn another_accounts_session_window_asks_its_link_for_no_folder() {
    let (w, link, p) = fed("plain output\r\n");
    link.with(|s| {
        s.folders.insert(p, "/home/owner".into());
        s.guest_of = Some("dana".into());
    });
    assert_eq!(pane_entry(&w, p).probe.read(), None);
}

#[test]
fn a_remote_session_window_records_no_pane_and_no_folder() {
    let (mut w, mut host, link) = idle(config());
    let p = w.focused_pane();
    link.with(|s| {
        s.folders.insert(p, "/home/remote".into());
        s.info = Some(crate::session::SessionInfoView {
            alias: Some("prod1".into()),
            ..super::super::session_tests::info(
                Role::ReadWrite,
                crate::session::ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            )
        });
    });
    w.on_wake(&mut host, Instant::now());
    assert!(matches!(
        w.registry_snapshot().kind,
        SnapshotKind::Remote { .. }
    ));
}

/// The pane `p` of what the window says for a layout file to be written.
fn open_pane(w: &TerminalWindow, commands: bool, p: PaneId) -> crate::instance::layouts::OpenPane {
    match w.open_window(commands).kind {
        crate::instance::layouts::OpenKind::Panes { panes, .. } => {
            panes.into_iter().find(|x| x.pane == p.0).expect("the pane")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_layout_saved_from_a_session_window_has_its_panes_programs() {
    let (w, link, p) = fed("plain output\r\n");
    // A pane the window had the service start with a program: written as
    // that program, as an ordinary window writes what it started a pane
    // with; nothing is read without the commands.
    link.with(|s| {
        s.started
            .insert(p, vec!["htop".into(), "-d".into(), "10".into()]);
        s.pids.insert(p, std::process::id());
    });
    let quiet = open_pane(&w, false, p);
    assert_eq!((quiet.started_with, quiet.running), (None, None));
    assert_eq!(link.with(|s| s.pid_reads.get(&p).copied().unwrap_or(0)), 0);
    let full = open_pane(&w, true, p);
    assert_eq!(
        full.started_with,
        Some(vec!["htop".into(), "-d".into(), "10".into()])
    );
    assert_eq!(full.running, None);
    assert_eq!(
        link.with(|s| s.pid_reads.get(&p).copied().unwrap_or(0)),
        0,
        "a known program needs no look"
    );
    // A pane of its profile's program: what runs in its foreground is read
    // from the process the service names for it (this test's own process
    // has no terminal in its foreground, so nothing runs).
    link.with(|s| s.started.clear());
    let shell = open_pane(&w, true, p);
    assert_eq!(shell.started_with, None);
    assert_eq!(shell.running, None);
    assert_eq!(link.with(|s| s.pid_reads.get(&p).copied().unwrap_or(0)), 1);
}
