//! The overview from the client's side (feature `OVERVIEW`): the tree and
//! a peek on a connection that is attached to nothing, the flat list of a
//! daemon without the overview, cleaned text, and the preview terminal
//! built from a peek's container.

mod support;

use std::time::Duration;

use crabitty_session_client::{ClientError, Connection, NO_PREVIEW, TreeAnswer, mirror};
use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode, SessionInfo};
use crabitty_session_proto::overview::{PEEK_CONTAINER_MAX, TreePane, TreeSession, TreeTab};
use crabitty_session_proto::{Limits, Message, ProtoError, features};
use crabitty_vt_core::config::{ClipboardAccess, EngineRole};
use crabitty_vt_core::grid::Color;
use support::{FakeDaemon, open_with, timing};

/// A connection whose daemon answers every request with `reply(request)`.
fn serving(
    f: u64,
    reply: impl Fn(&ControlMsg) -> Option<ControlMsg> + Send + 'static,
) -> (Connection, std::thread::JoinHandle<Vec<ControlMsg>>) {
    let (c, h) = open_with(timing(), move |mut d: FakeDaemon| {
        d.accept(f);
        let mut seen = Vec::new();
        while let Some(m) = d.recv(Duration::from_millis(1500)) {
            if let Message::Control(c) = m {
                if let Some(r) = reply(&c) {
                    d.control(r);
                }
                seen.push(c);
            }
        }
        seen
    });
    (c.expect("hello"), h)
}

fn info(name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(3),
        name: name.into(),
        tabs: 1,
        panes: 2,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: 1,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: true,
    }
}

fn pane(p: u64, title: &str) -> TreePane {
    TreePane {
        pane: PaneId(p),
        title: title.into(),
        cwd: Some("/srv/\u{1b}]8;;x\u{7}app".into()),
        program: "vi\u{202e}m".into(),
        cols: 80,
        rows: 24,
        focused: true,
        running: Some(true),
        exited: false,
        command_since_ms: None,
    }
}

/// A screen-mode container of an 80×24 engine that printed `text`.
fn container(text: &[u8]) -> Vec<u8> {
    use crabitty_session_proto::snapshot::{EncodeOptions, encode};
    let mut t = crabitty_vt_core::Terminal::new(crabitty_vt_core::Config::default());
    t.advance(text);
    let s = t.save_state(&crabitty_vt_core::snapshot::SaveOptions {
        history_rows: Some(0),
    });
    encode(
        &s,
        &t.engine_params(),
        &EncodeOptions {
            history_rows: Some(0),
            inline_images: false,
            seq: 0,
            input_ack: 0,
        },
    )
    .expect("container")
    .bytes
}

#[test]
fn tree_falls_back_to_the_flat_list_without_the_bit() {
    let (mut c, h) = serving(0, |m| {
        matches!(m, ControlMsg::ListSessions { dormant: true }).then(|| ControlMsg::SessionList {
            sessions: vec![info("work"), info("ev\x1bil")],
        })
    });
    assert_eq!(c.server().features & features::OVERVIEW, 0);
    match c.tree(true).expect("the flat list") {
        TreeAnswer::Flat(l) => {
            assert_eq!(
                l.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
                ["work", "evil"]
            );
        }
        other => panic!("{other:?}"),
    }
    // A peek is refused here, and nothing is sent.
    match c.peek(SessionId(3), PaneId(1)) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_PREVIEW),
        other => panic!("{other:?}"),
    }
    drop(c);
    let seen = h.join().unwrap();
    assert!(seen.contains(&ControlMsg::ListSessions { dormant: true }));
    assert!(
        !seen.iter().any(|m| matches!(
            m,
            ControlMsg::TreeRequest { .. } | ControlMsg::PanePeek { .. }
        )),
        "{seen:?}"
    );
}

#[test]
fn tree_and_peek_sanitise_text() {
    let screen = container(b"hello");
    let answer = screen.clone();
    let (mut c, h) = serving(features::OVERVIEW, move |m| match m {
        ControlMsg::TreeRequest { dormant: false } => Some(ControlMsg::SessionTree {
            sessions: vec![TreeSession {
                info: info("wo\x1b[2Jrk"),
                tabs: vec![TreeTab {
                    tab: TabId(1),
                    name: Some("lo\u{9b}gs".into()),
                    active: true,
                    panes: vec![pane(1, "ti\x07tle")],
                }],
                parked: vec![pane(2, "par\u{2066}ked")],
            }],
            truncated: true,
        }),
        ControlMsg::PanePeek { call, pane, .. } if pane.0 == 1 => Some(ControlMsg::PanePeeked {
            call: *call,
            pane: *pane,
            instance: Instance(4),
            cols: 80,
            rows: 24,
            container: answer.clone(),
        }),
        ControlMsg::PanePeek { pane, .. } => Some(ControlMsg::Error {
            code: ErrorCode::NotFound,
            message: "no such\x1b[31m pane".into(),
            about: ErrorAbout::Pane(*pane),
        }),
        _ => None,
    });
    let TreeAnswer::Tree(sessions, truncated) = c.tree(false).expect("a tree") else {
        panic!("no tree")
    };
    assert!(truncated);
    let s = &sessions[0];
    assert_eq!(s.info.name, "wo[2Jrk");
    assert_eq!(s.tabs[0].name.as_deref(), Some("logs"));
    assert_eq!(s.tabs[0].panes[0].title, "title");
    assert_eq!(s.parked[0].title, "parked");
    for p in [&s.tabs[0].panes[0], &s.parked[0]] {
        assert_eq!(p.cwd.as_deref(), Some("/srv/]8;;xapp"));
        assert_eq!(p.program, "vim");
    }
    // A peek: the container as it came, for the preview.
    let got = c.peek(SessionId(3), PaneId(1)).expect("a peek");
    assert_eq!(
        (got.pane, got.instance, got.cols, got.rows),
        (PaneId(1), Instance(4), 80, 24)
    );
    assert_eq!(got.container, screen);
    // A refusal: the daemon's code, its text cleaned.
    match c.peek(SessionId(3), PaneId(2)) {
        Err(ClientError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::NotFound);
            assert_eq!(message, "no such[31m pane");
        }
        other => panic!("{other:?}"),
    }
    drop(c);
    let seen = h.join().unwrap();
    let calls: Vec<u32> = seen
        .iter()
        .filter_map(|m| match m {
            ControlMsg::PanePeek { call, .. } => Some(*call),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0], calls[1], "each peek has its own call number");
}

#[test]
fn preview_terminal_restores_the_screen() {
    let c = container(b"\x1b[31mred words\x1b[0m and plain\r\nsecond line");
    let local = crabitty_vt_core::Config::default();
    let t = mirror::preview_terminal(&c, &local, &Limits::default()).expect("a preview");
    let row = t.grid().active_row(0).unwrap();
    assert!(
        row.text().starts_with("red words and plain"),
        "{}",
        row.text()
    );
    assert_eq!(row.cell(0).unwrap().style().fg, Color::Palette(1));
    assert_eq!(row.cell(12).unwrap().style().fg, Color::Default);
    assert!(
        t.grid()
            .active_row(1)
            .unwrap()
            .text()
            .starts_with("second line")
    );
    // For display only: no reply leaves it, no clipboard is reached.
    assert_eq!(t.config().role, EngineRole::Mirror);
    assert_eq!(t.config().clipboard.write, ClipboardAccess::Deny);
    assert_eq!(t.config().clipboard.read, ClipboardAccess::Deny);
    // A container over the peek's cap is refused before it is read, even
    // when the caps passed allow more.
    let mut big = c.clone();
    big.resize(PEEK_CONTAINER_MAX + 1, 0);
    match mirror::preview_terminal(&big, &local, &Limits::default()) {
        Err(mirror::MirrorError::Protocol(ProtoError::TooLarge { .. })) => {}
        other => panic!("{:?}", other.map(|_| ())),
    }
    // Garbage is refused, not shown.
    assert!(mirror::preview_terminal(b"HMSS\x01\xff", &local, &Limits::default()).is_err());
}
