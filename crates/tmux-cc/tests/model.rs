//! The server model kept in step with notifications (spec 11.2). Streams
//! are the hand-written fixtures of `fixtures/mod.rs` (from the tmux
//! manual, not recordings).

mod fixtures;

use crabitty_tmux_cc::model::{Change, MAX_ENTRIES};
use crabitty_tmux_cc::{ControlParser, Notification, ServerModel, TreeSpec};

/// Feeds a stream; reply bodies are routed to the loaders by their command
/// number as the fixture defines them (264 version, 265 windows).
fn run(model: &mut ServerModel, stream: &[u8]) -> Vec<Change> {
    let mut p = ControlParser::new();
    let mut changes = Vec::new();
    for n in p.feed(stream).unwrap() {
        if let Notification::Reply {
            number: 265, lines, ..
        } = &n
        {
            let s = model.attached_id().unwrap();
            changes.extend(model.load_windows(s, lines).unwrap());
        }
        changes.extend(model.apply(&n));
    }
    changes
}

#[test]
fn attach_fixture_builds_the_model() {
    let mut m = ServerModel::new();
    let ch = run(&mut m, fixtures::ATTACH);
    assert_eq!(m.attached().unwrap().name, "main");
    let w: Vec<_> = m
        .windows()
        .iter()
        .map(|w| (w.id, w.index, w.name.clone()))
        .collect();
    assert_eq!(
        w,
        vec![
            (1, Some(0), "editor".to_string()),
            (2, Some(1), "logs and more".to_string())
        ]
    );
    // The later `%layout-change` restacked window 1.
    let w1 = m.window(1).unwrap();
    assert!(matches!(
        w1.tree,
        Some(TreeSpec::Split {
            horizontal: false,
            ..
        })
    ));
    assert_eq!(w1.active_pane, Some(2));
    assert_eq!((m.pane(1).unwrap().cols, m.pane(1).unwrap().rows), (80, 12));
    assert_eq!((m.pane(2).unwrap().cols, m.pane(2).unwrap().rows), (80, 11));
    assert_eq!(m.pane(3).unwrap().window, Some(2));
    assert_eq!(m.current_window(), Some(2));
    assert!(m.window(2).unwrap().active);
    assert!(!m.window(1).unwrap().active);
    assert!(ch.contains(&Change::PaneAdded(3)));
    assert!(ch.contains(&Change::Layout(1)));
    assert!(ch.contains(&Change::WindowRenamed(2)));
    assert!(ch.contains(&Change::CurrentWindow(2)));
}

fn base() -> ServerModel {
    let mut m = ServerModel::new();
    run(&mut m, fixtures::ATTACH);
    m
}

#[test]
fn layout_change_adds_and_removes_panes() {
    let mut m = base();
    let ch = m.apply(&Notification::LayoutChange {
        window: 1,
        layout: "0000,80x24,0,0{40x24,0,0,1,39x24,41,0,9}".into(),
        zoomed: false,
    });
    assert!(ch.contains(&Change::PaneClosed(2)));
    assert!(ch.contains(&Change::PaneAdded(9)));
    assert!(ch.contains(&Change::Layout(1)));
    assert!(m.pane(2).is_none());
    assert_eq!(
        m.panes_of(1).iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![1, 9]
    );
}

#[test]
fn zoom_flag_follows_layout_change() {
    let mut m = base();
    m.apply(&Notification::LayoutChange {
        window: 1,
        layout: "c0de,80x24,0,0[80x12,0,0,1,80x11,0,13,2]".into(),
        zoomed: true,
    });
    assert!(m.window(1).unwrap().zoomed);
    // The full layout is kept while zoomed, so both panes stay.
    assert_eq!(m.panes_of(1).len(), 2);
}

#[test]
fn unusable_layout_is_reported_and_panes_kept_for_parseable_ones() {
    let mut m = base();
    let ch = m.apply(&Notification::LayoutChange {
        window: 1,
        layout: "garbage".into(),
        zoomed: false,
    });
    assert_eq!(ch, vec![Change::LayoutUnusable(1)]);
    assert!(m.window(1).unwrap().tree.is_none());
    assert_eq!(
        m.panes_of(1).len(),
        2,
        "an unparseable layout removes nothing"
    );

    let ch = m.apply(&Notification::LayoutChange {
        window: 1,
        layout: "0000,80x24,0,0{40x24,0,0,1,38x24,42,0,2}".into(),
        zoomed: false,
    });
    assert!(ch.contains(&Change::LayoutUnusable(1)));
    assert!(m.window(1).unwrap().tree.is_none());
}

#[test]
fn window_add_and_close() {
    let mut m = base();
    assert_eq!(
        m.apply(&Notification::WindowAdd { window: 7 }),
        vec![Change::WindowAdded(7)]
    );
    assert_eq!(
        m.apply(&Notification::WindowAdd { window: 7 }),
        vec![],
        "once"
    );
    assert!(m.window(7).is_some());
    let ch = m.apply(&Notification::WindowClose { window: 1 });
    assert_eq!(
        ch,
        vec![
            Change::PaneClosed(1),
            Change::PaneClosed(2),
            Change::WindowClosed(1)
        ]
    );
    assert!(m.window(1).is_none());
    assert!(m.pane(1).is_none());
    assert_eq!(m.apply(&Notification::WindowClose { window: 1 }), vec![]);
}

#[test]
fn pause_continue_and_modes() {
    let mut m = base();
    assert_eq!(
        m.apply(&Notification::Pause { pane: 1 }),
        vec![Change::Paused(1)]
    );
    assert!(m.pane(1).unwrap().paused);
    assert_eq!(
        m.apply(&Notification::Continue { pane: 1 }),
        vec![Change::Continued(1)]
    );
    assert!(!m.pane(1).unwrap().paused);
    assert_eq!(
        m.apply(&Notification::PaneModeChanged { pane: 1 }),
        vec![Change::PaneMode(1)]
    );
    m.set_pane_mode(1, true);
    assert!(m.pane(1).unwrap().in_mode);
    assert_eq!(
        m.apply(&Notification::Pause { pane: 99 }),
        vec![],
        "unknown pane"
    );
}

#[test]
fn session_switch_drops_other_sessions_windows() {
    let mut m = base();
    let ch = m.apply(&Notification::SessionChanged {
        session: 5,
        name: "other".into(),
    });
    assert!(ch.contains(&Change::WindowClosed(1)));
    assert!(ch.contains(&Change::WindowClosed(2)));
    assert!(ch.contains(&Change::Session));
    assert_eq!(m.attached().unwrap().name, "other");
    assert!(m.windows().is_empty());
    m.apply(&Notification::SessionRenamed {
        session: None,
        name: "renamed".into(),
    });
    assert_eq!(m.attached().unwrap().name, "renamed");
}

#[test]
fn exit_is_recorded() {
    let mut m = base();
    assert_eq!(
        m.apply(&Notification::Exit {
            reason: Some("server exited".into())
        }),
        vec![Change::Exited]
    );
    assert_eq!(m.exited(), Some(&Some("server exited".to_string())));
}

#[test]
fn list_replies() {
    let mut m = ServerModel::new();
    m.load_sessions(&[b"$0 main".to_vec(), b"$3 with space".to_vec()])
        .unwrap();
    assert_eq!(
        m.sessions()
            .map(|s| (s.id, s.name.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "main"), (3, "with space")]
    );
    assert!(m.load_sessions(&[b"0 main".to_vec()]).is_err());

    m.apply(&Notification::SessionChanged {
        session: 3,
        name: "with space".into(),
    });
    m.load_windows(3, &[b"$3 @4 0 1 1 0000,80x24,0,0,6 w".to_vec()])
        .unwrap();
    assert!(m.window(4).unwrap().zoomed);
    m.load_panes(&[b"%6 @4 1 80 24 0 1 3 5 1200 4242".to_vec()])
        .unwrap();
    let p = m.pane(6).unwrap();
    assert!(p.alternate);
    assert_eq!(p.cursor, (3, 5));
    assert_eq!(p.history, 1200);
    assert_eq!(p.pid, Some(4242));
    assert_eq!(m.window(4).unwrap().active_pane, Some(6));
    // `pane_pid` is optional and checked: empty, 0, 1, too long or not a
    // number is no process id (the line still counts).
    for pid in [
        &b""[..],
        b"0",
        b"1",
        b"99999999999",
        b"-5",
        b"12x",
        b"\x1b[31m",
    ] {
        let mut l = b"%6 @4 1 80 24 0 1 3 5 1200 ".to_vec();
        l.extend_from_slice(pid);
        m.load_panes(&[l]).unwrap();
        assert_eq!(m.pane(6).unwrap().pid, None, "{pid:?}");
    }

    for bad in [
        &b"%6 @4 1 80 24 0 1 3 5"[..],
        b"%6 @4 1 80 24 0 1 3 5 1",
        b"%6 @4 1 80 24 0 1 3 5 1 7 8",
        b"%6 @4 1 80 24 0 2 3 5 1 7",
        b"6 @4 1 80 24 0 1 3 5 1 7",
        b"%6 @4 1 70000 24 0 1 3 5 1 7",
    ] {
        assert!(
            m.load_panes(&[bad.to_vec()]).is_err(),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
    assert!(m.load_windows(3, &[b"$3 @4 0 1 1".to_vec()]).is_err());
    // A later listing without the window removes it.
    let ch = m.load_windows(3, &[]).unwrap();
    assert!(ch.contains(&Change::WindowClosed(4)));
}

#[test]
fn tables_are_bounded() {
    let mut m = base();
    let mut limited = false;
    for w in 100..100 + MAX_ENTRIES as u32 + 10 {
        if m.apply(&Notification::WindowAdd { window: w })
            .contains(&Change::LimitReached)
        {
            limited = true;
        }
    }
    assert!(limited);
    assert!(m.windows().len() <= MAX_ENTRIES);
}
