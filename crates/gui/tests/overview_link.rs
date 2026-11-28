//! The GUI connector's overview links: one unattached connection per
//! daemon, shared by its links and closed with the last one; the tree and
//! a pane's screen from a `TestDaemon`; the local daemon never started.
//! Headless; never the user's runtime folder or daemon.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::Waker;
use crabitty_core::session::{
    AttachTarget, OVERVIEW_NOT_RUNNING, OverviewAnswer, OverviewLink, OverviewTarget, OverviewTree,
    Role, SessionConnector, ViewMode,
};
use crabitty_gui::Connector;
use crabitty_session_proto::msg::{ControlMsg, LimitSummary};
use crabitty_session_proto::{Decoder, Encoder, Limits, MIN_MAX_FRAME, Message, features};
use crabitty_session_transport::Endpoint;
use crabitty_sessiond::testing::TestDaemon;
use crabitty_vt_core::grid::Color;

const T: Duration = Duration::from_secs(20);

#[derive(Default)]
struct CountWaker(AtomicUsize);

impl Waker for CountWaker {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A private folder (0700) as a runtime folder holds a daemon's folder.
fn private() -> PathBuf {
    crabitty_sessiond::testing::private_root().unwrap()
}

/// The first answer of `link` (waiting for it).
fn answer(link: &mut dyn OverviewLink) -> OverviewAnswer {
    let mut got = None;
    eventually("an answer", || {
        got = link.take_answers().into_iter().next();
        got.is_some()
    });
    got.unwrap()
}

fn waker() -> Arc<dyn Waker> {
    Arc::new(CountWaker::default())
}

/// A daemon in miniature on `path`: it answers the hello and every
/// `TreeRequest` (one empty tree), and counts connections opened and
/// closed.
#[derive(Default)]
struct Counts {
    opened: AtomicUsize,
    closed: AtomicUsize,
    trees: AtomicUsize,
}

fn counting_daemon(path: &std::path::Path) -> Arc<Counts> {
    let listener = UnixListener::bind(path).unwrap();
    let counts = Arc::new(Counts::default());
    let c = counts.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { return };
            c.opened.fetch_add(1, Ordering::SeqCst);
            let c = c.clone();
            std::thread::spawn(move || {
                let mut dec = Decoder::new(Limits::default());
                let mut enc = Encoder::new(MIN_MAX_FRAME, false);
                let mut buf = [0u8; 16 << 10];
                let mut send = |s: &mut std::os::unix::net::UnixStream, m: ControlMsg| {
                    let mut out = Vec::new();
                    enc.encode(&Message::Control(m), &mut out).unwrap();
                    s.write_all(&out).is_ok()
                };
                loop {
                    let n = s.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        c.closed.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                    if dec.push(&buf[..n]).is_err() {
                        return;
                    }
                    while let Ok(Some(m)) = dec.next() {
                        let reply = match m {
                            Message::Control(ControlMsg::ClientHello { features: f, .. }) => {
                                let f = f & !features::ZSTD;
                                dec.set_features(f);
                                ControlMsg::ServerHello {
                                    version: 1,
                                    app_version: "counting".into(),
                                    daemon_epoch: Default::default(),
                                    host_label: "counting".into(),
                                    daemon_key_id: None,
                                    conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                                    saved_state_version:
                                        crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                                    features: f,
                                    max_frame: MIN_MAX_FRAME,
                                    admin: true,
                                    role_ceiling: Role::ReadWrite,
                                    limits: LimitSummary::default(),
                                }
                            }
                            Message::Control(ControlMsg::TreeRequest { .. }) => {
                                c.trees.fetch_add(1, Ordering::SeqCst);
                                ControlMsg::SessionTree {
                                    sessions: Vec::new(),
                                    truncated: false,
                                }
                            }
                            _ => continue,
                        };
                        if !send(&mut s, reply) {
                            return;
                        }
                    }
                }
            });
        }
    });
    counts
}

#[test]
fn one_connection_per_target_is_shared_and_closed_on_drop() {
    let dir = private();
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join("run"))
            .unwrap();
    }
    let path = dir.join("run").join("d.sock");
    let counts = counting_daemon(&path);
    let c = Connector::new(&Config::default()).with_endpoint(Endpoint { path });
    let mut a = c.overview(OverviewTarget::Local, waker()).unwrap();
    let mut b = c.overview(OverviewTarget::Local, waker()).unwrap();
    a.ask_tree(true);
    b.ask_tree(true);
    for l in [&mut a, &mut b] {
        match answer(&mut **l) {
            OverviewAnswer::Tree(Ok(OverviewTree::Tree { sessions, .. })) => {
                assert!(sessions.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }
    // Two links, two trees, one connection.
    assert_eq!(counts.opened.load(Ordering::SeqCst), 1);
    assert_eq!(counts.trees.load(Ordering::SeqCst), 2);
    // Each link has its own answers: nothing more for either.
    assert!(a.take_answers().is_empty() && b.take_answers().is_empty());
    // The connection stays while one link lives, and closes with the last.
    drop(a);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(counts.closed.load(Ordering::SeqCst), 0);
    drop(b);
    eventually("the connection closed", || {
        counts.closed.load(Ordering::SeqCst) == 1
    });
    // A new link makes a new connection.
    let mut d = c.overview(OverviewTarget::Local, waker()).unwrap();
    d.ask_tree(true);
    let _ = answer(&mut *d);
    assert_eq!(counts.opened.load(Ordering::SeqCst), 2);
    drop(d);
    // A bad alias is refused at once, with nothing dialled.
    assert!(
        c.overview(OverviewTarget::Ssh("-oProxyCommand=x".into()), waker())
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn peek_decodes_to_a_terminal() {
    let td = TestDaemon::scripted().expect("test daemon");
    let c = Connector::new(&Config::default()).with_endpoint(td.endpoint());
    // A session to look at, made by a window's attachment.
    let session_link = c
        .attach(
            AttachTarget::Local {
                session: Some("peeked".into()),
                new: true,
                launch: None,
            },
            Role::ReadWrite,
            ViewMode::Follow,
            waker(),
        )
        .unwrap();
    eventually("a pane", || !td.scripts().started().is_empty());
    let pane = td.scripts().started()[0];
    td.scripts()
        .output(pane, b"\x1b[31mred words\x1b[0m and plain\r\n");
    let counted = Arc::new(CountWaker::default());
    let mut link = c.overview(OverviewTarget::Local, counted.clone()).unwrap();
    // The tree lists it with its pane.
    let found = Arc::new(Mutex::new(None));
    eventually("the session in the tree", || {
        link.ask_tree(true);
        if let OverviewAnswer::Tree(Ok(OverviewTree::Tree { sessions, .. })) = answer(&mut *link)
            && let Some(s) = sessions.iter().find(|s| s.info.name == "peeked")
        {
            let panes: Vec<_> = s.tabs.iter().flat_map(|t| t.panes.iter()).collect();
            if panes.iter().any(|p| p.pane == pane) {
                *found.lock().unwrap() = Some(s.info.id);
                return true;
            }
        }
        false
    });
    let session = found.lock().unwrap().unwrap();
    // The peek arrives as a terminal for display, in colour.
    eventually("the red words on the preview", || {
        link.ask_peek(session, pane);
        match answer(&mut *link) {
            OverviewAnswer::Peek {
                session: s,
                pane: p,
                result: Ok(peek),
            } => {
                assert_eq!((s, p), (session, pane));
                assert!(peek.terminal.is_display_only());
                assert!(peek.cols > 0 && peek.rows > 0);
                let t = &peek.terminal;
                let Some(at) = (0..t.size().rows).find(|r| {
                    t.grid()
                        .active_row(*r)
                        .is_some_and(|row| row.text().contains("red words"))
                }) else {
                    return false;
                };
                let row = t.grid().active_row(at).unwrap();
                let fg = row
                    .cells()
                    .find(|c| !c.cell().is_empty())
                    .map(|c| c.style().fg);
                assert_eq!(fg, Some(Color::Palette(1)));
                true
            }
            other => panic!("{other:?}"),
        }
    });
    assert!(counted.0.load(Ordering::Relaxed) >= 2, "answers wake");
    // A pane of no session is a sentence, and the link goes on.
    link.ask_peek(session, crabitty_session_proto::ids::PaneId(999_999));
    match answer(&mut *link) {
        OverviewAnswer::Peek {
            result: Err(why), ..
        } => assert!(why.starts_with("No preview: "), "{why}"),
        other => panic!("{other:?}"),
    }
    link.ask_tree(false);
    assert!(matches!(answer(&mut *link), OverviewAnswer::Tree(Ok(_))));
    session_link.detach();
}

#[test]
fn the_local_daemon_is_not_started_for_the_overview() {
    let dir = private();
    let path = dir.join("run").join("none.sock");
    let c = Connector::new(&Config::default()).with_endpoint(Endpoint { path });
    let mut link = c.overview(OverviewTarget::Local, waker()).unwrap();
    link.ask_tree(true);
    match answer(&mut *link) {
        OverviewAnswer::Tree(Err(why)) => assert_eq!(why, OVERVIEW_NOT_RUNNING),
        other => panic!("{other:?}"),
    }
    link.ask_peek(
        crabitty_session_proto::ids::SessionId(1),
        crabitty_session_proto::ids::PaneId(1),
    );
    match answer(&mut *link) {
        OverviewAnswer::Peek {
            result: Err(why), ..
        } => assert_eq!(why, OVERVIEW_NOT_RUNNING),
        other => panic!("{other:?}"),
    }
    assert!(!dir.join("run").exists(), "a daemon's folder was made");
    let _ = std::fs::remove_dir_all(&dir);
}
