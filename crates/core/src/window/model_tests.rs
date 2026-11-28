//! The window keeps its layout in the session model (WP-GUIA,
//! `docs/specs/remote-sessions.md` 5.1): after every action the window's
//! panes, tabs and tray agree with its `SessionLayout`, and that layout is
//! a valid session document.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use crabitty_config::{ActionRef, Config};
use crabitty_pty::ExitStatus;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::layout::PaneFacts;
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::TerminalWindow;
use crate::layout::PaneId;
use crate::session_layout::{IdentityIds, SessionLayout};
use crate::{ClipboardKind, ClipboardToken, Host, Pane, PointerShape, PromptId, Waker};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

struct NoHost;

impl Host for NoHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<ExitStatus>) {}
}

fn pane(config: &Config) -> Pane {
    let size = crabitty_vt_core::Size::new(80, 24);
    Pane::message(
        "",
        "test",
        crate::apply::engine_config(config, size),
        Arc::new(NoWake),
    )
}

fn window() -> TerminalWindow {
    // Closing and dismissing without a question (the panes here run no
    // program, but a parked pane without shell integration counts as
    // running).
    let mut config = Config::default();
    config.tabs.confirm_close = crabitty_config::model::ConfirmClose::Never;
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
        width: 1200,
        height: 800,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let first = pane(&config);
    let mut w = TerminalWindow::new(config.clone(), first, renderer);
    w.disable_discovery();
    w.set_pane_spawner(Box::new(move |_| Ok(pane(&config))));
    w
}

fn run(w: &mut TerminalWindow, action: &str) {
    let a = ActionRef::parse(action).expect("valid action");
    w.perform(&mut NoHost, &a).expect("action runs");
}

/// Every pane the window keeps is in exactly one tab tree or the tray of
/// its model and the other way round; tabs, focus and tray order agree;
/// the model is a valid session document.
fn assert_agrees(w: &TerminalWindow) {
    let l = w.session_layout();
    assert_eq!(l.check(), Ok(()));
    let tabs: Vec<_> = l.tabs().iter().map(|t| t.id()).collect();
    assert_eq!(w.tabs(), tabs);
    assert_eq!(l.active_tab(), Some(w.active_tab()));
    assert_eq!(l.focused_pane(), Some(w.focused_pane()));
    let parked: Vec<PaneId> = l.tray().iter().map(|c| c.pane()).collect();
    assert_eq!(w.parked_panes(), parked);
    for (task, card) in w.tray().tasks().iter().zip(l.tray()) {
        assert_eq!(task.state, card.task_state());
        assert_eq!(task.title, card.title());
        assert_eq!(task.unseen, card.unseen());
    }
    let mut ids = w.pane_ids();
    ids.extend(parked);
    let model: BTreeSet<PaneId> = l.pane_ids().into_iter().collect();
    let window: BTreeSet<PaneId> = w.panes.keys().copied().collect();
    assert_eq!(ids.len(), model.len(), "no pane twice");
    assert_eq!(model, window, "the window's panes are the model's");
    // A local window's model is a valid session document.
    let facts = |p: PaneId| PaneFacts {
        pane: crabitty_session_proto::ids::PaneId(p.0),
        instance: crabitty_session_proto::ids::Instance(0),
        profile: None,
        program: String::new(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    };
    let mut doc = l.to_doc(&IdentityIds, &facts);
    doc.name = "local".into();
    doc.cols = 80;
    doc.rows = 24;
    let back = SessionLayout::from_doc(&doc, &mut IdentityIds).expect("valid document");
    assert_eq!(&back, l);
}

#[test]
fn tabs_splits_and_focus_live_in_the_model() {
    let mut w = window();
    assert_agrees(&w);
    for action in [
        "split_right",
        "split_down",
        "focus_pane:left",
        "toggle_zoom",
        "next_pane",
        "resize_pane:right",
        "equalize_panes",
        "new_tab",
        "split_right",
        "rename_tab",
        "move_tab_left",
        "next_tab",
        "duplicate_tab",
        "goto_tab:2",
        "previous_pane",
        "close_pane",
        "close_tab",
    ] {
        run(&mut w, action);
        assert_agrees(&w);
    }
    assert_eq!(w.tabs().len(), 2);
}

#[test]
fn parking_lives_in_the_model() {
    let mut w = window();
    run(&mut w, "split_right");
    let first = w.focused_pane();
    // Its slot closes; the other pane takes the tab.
    run(&mut w, "park_pane");
    assert_agrees(&w);
    assert_eq!(w.parked_panes(), vec![first]);
    let other = w.focused_pane();
    // The last pane of its tab: a shell takes its place.
    run(&mut w, "park_pane");
    assert_agrees(&w);
    assert_eq!(w.parked_panes(), vec![first, other]);
    run(&mut w, &format!("restore_parked_split:id={}", first.0));
    assert_agrees(&w);
    run(&mut w, "restore_parked_tab:last");
    assert_agrees(&w);
    assert!(w.parked_panes().is_empty());
    // Restoring here parks the shell it replaces.
    run(&mut w, "park_pane");
    run(&mut w, "restore_parked_here:last");
    assert_agrees(&w);
    assert_eq!(w.parked_panes().len(), 1);
    run(&mut w, "dismiss_parked");
    assert_agrees(&w);
    assert!(w.parked_panes().is_empty());
}

#[test]
fn moving_a_divider_keeps_the_rest_of_the_model() {
    let mut w = window();
    // Three panes: parking one closes its slot and leaves a divider.
    run(&mut w, "split_right");
    run(&mut w, "split_right");
    run(&mut w, "park_pane");
    let tab = w.active_tab();
    let before = w.tab_tree(tab).unwrap().clone();
    run(&mut w, "resize_pane:left");
    assert_ne!(w.tab_tree(tab).unwrap(), &before);
    assert_eq!(w.parked_panes().len(), 1);
    assert_agrees(&w);
}
