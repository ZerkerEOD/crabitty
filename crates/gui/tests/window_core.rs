//! A window that is a session from its first frame, against a private
//! `TestDaemon` (never the user's runtime folder or service): the window's
//! environment reaches the panes it asks for (without an ordinary window's
//! name), the service picks a free name so that twenty windows opened at
//! once all get their own session, a session is made from a whole layout,
//! and a tab leaves its session for a session of its own.

#![cfg(target_os = "linux")]

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::Waker;
use crabitty_core::session::{
    AttachTarget, ConnectionState, LayoutSession, Role, SessionConnector, SessionLink,
    SessionUpdate, ViewMode,
};
use crabitty_gui::Connector;
use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::layout::{Node, Progress, TabDoc};
use crabitty_sessiond::testing::TestDaemon;

const T: Duration = Duration::from_secs(30);

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The first update `f` picks out, waiting at most [`T`].
fn wait_for<R>(
    link: &dyn SessionLink,
    what: &str,
    mut f: impl FnMut(SessionUpdate) -> Option<R>,
) -> R {
    let deadline = Instant::now() + T;
    loop {
        for u in link.take_updates() {
            if let SessionUpdate::Connection(ConnectionState::Closed(why)) = &u {
                panic!("{what}: the link closed: {why}");
            }
            if let Some(r) = f(u) {
                return r;
            }
        }
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn connected(link: &dyn SessionLink) -> bool {
    matches!(link.info().state, ConnectionState::Connected { .. })
}

/// A new window's session, as a window that is a session only because new
/// windows are kept running asks for it.
fn default_window() -> AttachTarget {
    AttachTarget::Local {
        session: Some("session-".into()),
        new: true,
        launch: None,
    }
}

fn os(k: &str, v: &str) -> (OsString, OsString) {
    (k.into(), v.into())
}

#[test]
fn the_windows_environment_reaches_its_panes_without_a_windows_name() {
    let td = TestDaemon::scripted().expect("test daemon");
    let window = format!("{}_WINDOW", crabitty_brand::ENV_PREFIX);
    let connector = Connector::new(&Config::default())
        .with_endpoint(td.endpoint())
        .with_window_env(vec![
            os("MARK", "from-the-window"),
            os("EDITOR", "hx"),
            os(&window, "default-1"),
            os("GSK_RENDERER", "ngl"),
        ]);
    let link = connector
        .attach(
            default_window(),
            Role::ReadWrite,
            ViewMode::Follow,
            Arc::new(NoWake),
        )
        .expect("attach starts");
    eventually("the window is attached", || connected(&*link));
    eventually("the service started the pane", || {
        !td.scripts().started().is_empty()
    });
    let first = td.scripts().started()[0];
    let env = td
        .scripts()
        .request(first)
        .env
        .expect("the pane got the window's environment");
    assert_eq!(env.get("MARK"), Some("from-the-window".into()));
    assert_eq!(env.get("EDITOR"), Some("hx".into()));
    // An ordinary window's name never reaches a pane of a session, nor
    // does what the window set for its own toolkit.
    assert_eq!(env.get(&window), None);
    assert_eq!(env.get("GSK_RENDERER"), None);
    // The service named the session from the stem.
    assert_eq!(link.info().name, "session-1");
    // A tab asked for later on the same connection gets it too.
    let tabs = td.scripts().started().len();
    link.send_intent(crabitty_session_proto::intent::Intent::NewTab(
        Launch::default(),
    ));
    eventually("a second pane", || td.scripts().started().len() > tabs);
    let second = *td.scripts().started().last().unwrap();
    let env = td.scripts().request(second).env.expect("the window's");
    assert_eq!(env.get("MARK"), Some("from-the-window".into()));
}

#[test]
fn twenty_windows_opened_at_once_each_get_a_session_of_their_own() {
    let td = TestDaemon::scripted().expect("test daemon");
    let connector = Arc::new(
        Connector::new(&Config::default())
            .with_endpoint(td.endpoint())
            .with_window_env(vec![os("MARK", "x")]),
    );
    // Every attach runs on its own thread at once: no name is chosen from
    // a list that another window changes meanwhile.
    let links: Vec<Box<dyn SessionLink>> = (0..20)
        .map(|_| {
            connector
                .attach(
                    default_window(),
                    Role::ReadWrite,
                    ViewMode::Follow,
                    Arc::new(NoWake),
                )
                .expect("attach starts")
        })
        .collect();
    for (i, l) in links.iter().enumerate() {
        eventually(&format!("window {i} is attached"), || connected(&**l));
    }
    let names: BTreeSet<String> = links.iter().map(|l| l.info().name).collect();
    assert_eq!(names.len(), 20, "{names:?}");
    let want: BTreeSet<String> = (1..=20).map(|i| format!("session-{i}")).collect();
    assert_eq!(names, want);
    let listed = connector.list(None).expect("the list");
    assert_eq!(listed.len(), 20);
}

/// Two tabs of one pane each, the first one active.
fn two_tabs() -> LayoutSession {
    let mut layout = crabitty_core::session::one_pane_layout(80, 24, None);
    let pane = wire::PaneId(2);
    let mut second = layout.panes[0].clone();
    second.pane = pane;
    layout.panes.push(second);
    layout.tabs.push(TabDoc {
        id: wire::TabId(2),
        name: Some("logs".into()),
        root: Node::Leaf(pane),
        focused: pane,
        zoomed: None,
        history: vec![pane],
        bell: false,
        activity: false,
        progress: Progress::default(),
    });
    LayoutSession {
        layout,
        launches: vec![
            Launch {
                profile: None,
                cwd: Some("/".into()),
                argv: None,
            },
            Launch::default(),
        ],
        name: Some("restored".into()),
        free_name: true,
        preludes: Vec::new(),
        kept_text: false,
        remotes: Vec::new(),
    }
}

#[test]
fn a_session_is_made_from_a_whole_layout_and_a_tab_leaves_it() {
    let td = TestDaemon::scripted().expect("test daemon");
    let connector = Connector::new(&Config::default())
        .with_endpoint(td.endpoint())
        .with_window_env(vec![os("MARK", "x")]);
    // Taken already: the service picks the next free name.
    let first = connector
        .attach_layout(two_tabs(), Arc::new(NoWake))
        .expect("starts");
    eventually("the first is attached", || connected(&*first));
    let link = connector
        .attach_layout(two_tabs(), Arc::new(NoWake))
        .expect("starts");
    let tabs = wait_for(&*link, "a layout of two tabs", |u| match u {
        SessionUpdate::Layout(v) if v.layout.tabs().len() == 2 => {
            Some(v.layout.tabs().iter().map(|t| t.id()).collect::<Vec<_>>())
        }
        _ => None,
    });
    assert_eq!(link.info().name, "restored-2");
    // Both panes started, the first in its folder.
    eventually("four panes in all", || td.scripts().started().len() == 4);
    let cwd: Vec<_> = td
        .scripts()
        .started()
        .iter()
        .map(|p| td.scripts().request(*p).launch.cwd)
        .collect();
    assert_eq!(cwd.iter().filter(|c| c.as_deref() == Some("/")).count(), 2);
    // The link learns which session it shows: the id and the time of
    // making the service lists for it.
    eventually("the link knows its session's stamp", || {
        link.made().is_some()
    });
    let made = link.made().expect("the stamp");
    let mine = connector
        .list(None)
        .expect("the list")
        .into_iter()
        .find(|s| s.name == "restored-2")
        .expect("listed");
    assert_eq!(
        (made.id, made.created_ms),
        (mine.id.0, mine.created_ms),
        "the stamp is the listed session's"
    );
    // The second tab leaves for a session of its own, named as a new
    // window's session is: the stem and the first free number.
    assert!(link.break_tab(tabs[1], "session"), "the link can ask");
    // The answer and the layout without the tab, in whichever order
    // (one batch of updates may hold both).
    let (mut broken, mut one_tab) = (None, false);
    let deadline = Instant::now() + T;
    while broken.is_none() || !one_tab {
        for u in link.take_updates() {
            match u {
                SessionUpdate::TabBroken { tab, result } if tab == tabs[1] => {
                    broken = Some(result.expect("the service made it"));
                }
                SessionUpdate::Layout(v) => one_tab = v.layout.tabs().len() == 1,
                SessionUpdate::Connection(ConnectionState::Closed(why)) => {
                    panic!("the link closed: {why}")
                }
                _ => {}
            }
        }
        assert!(
            Instant::now() < deadline,
            "answer {broken:?}, one tab {one_tab}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let broken = broken.expect("the answer");
    assert_eq!(broken.name, "session-1");
    let listed = connector.list(None).expect("the list");
    assert!(
        listed
            .iter()
            .any(|s| s.id == broken.session && s.name == broken.name),
        "{listed:?}"
    );
    assert_eq!(listed.len(), 3);
    // Its panes kept running: nothing was started for it.
    assert_eq!(td.scripts().started().len(), 4);
    // A new window attaches to it as the window asks for it: by `$ID`,
    // through the target the core makes of that request.
    let mut w = crabitty_core::instance::window_birth(
        &Config::default(),
        &crabitty_core::instance::Birth::TabMove {
            from_session: Some(true),
        },
    )
    .expect("a session window");
    w.session = Some(format!("${}", broken.session.0));
    w.new = false;
    let target = crabitty_core::instance::session_target(&w, None);
    assert_eq!(
        target,
        AttachTarget::Local {
            session: Some(format!("${}", broken.session.0)),
            new: false,
            launch: None,
        }
    );
    let moved = connector
        .attach(target, Role::ReadWrite, ViewMode::Follow, Arc::new(NoWake))
        .expect("attach starts");
    let panes = wait_for(&*moved, "the new session's layout", |u| match u {
        SessionUpdate::Layout(v) => Some((v.layout.tabs().len(), v.layout.pane_ids().len())),
        _ => None,
    });
    assert_eq!(panes, (1, 1), "the tab with its pane");
    assert_eq!(moved.info().name, broken.name);
    // Attaching started nothing: the tab's program is the one that ran.
    assert_eq!(td.scripts().started().len(), 4);
}

#[test]
fn a_restored_window_s_kept_text_reaches_its_session() {
    let td = TestDaemon::scripted().expect("test daemon");
    let connector = Connector::new(&Config::default()).with_endpoint(td.endpoint());
    let mut session = two_tabs();
    session.preludes = vec![
        b"\x1b[33mkept line of the first pane\x1b[m\r\n".to_vec(),
        b"\x1b[2mThe program of this pane was not started again.\x1b[0m\r\n".to_vec(),
    ];
    session.kept_text = true;
    let link = connector
        .attach_layout(session, Arc::new(NoWake))
        .expect("starts");
    eventually("attached", || connected(&*link));
    let panes = td.scripts().started();
    assert_eq!(panes.len(), 2);
    let shown = |p: wire::PaneId, needle: &str| {
        td.handle().panes().get(p).is_some_and(|h| {
            let pane = h.pane();
            let t = pane.lock();
            (0..t.size().rows).any(|r| {
                t.grid()
                    .active_row(r)
                    .is_some_and(|row| row.text().contains(needle))
            })
        })
    };
    eventually("each pane shows its own first lines", || {
        shown(panes[0], "kept line of the first pane")
            && shown(panes[1], "was not started again")
            && !shown(panes[1], "kept line")
    });
}
