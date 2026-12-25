//! The pointer in session windows: the press that focuses a pane acts
//! there before the session daemon's document arrives; focus follows the
//! pointer with one focus change on its way at a time; the session daemon,
//! not the window, reports focus to the programs of a window that follows
//! the session; independent and read-only views focus at once, locally.
//!
//! Each test runs against a scripted session daemon of both kinds: one
//! that sends a document for every intent, and one that answers an intent
//! that changes nothing with `Applied` at the current revision and no
//! document. Every test sets `splits.focus_follows_mouse` itself.

use std::sync::Arc;
use std::time::Instant;

use crabitty_config::{ActionRef, Config};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_vt_core::input::{Modifiers, MouseButton};

use super::TerminalWindow;
use super::model::wp;
use super::session_tests::{
    FakeLink, TestHost, Typed, ctx_apply, info, layout_update, split_layout, typed_mirror,
    window_with,
};
use crate::layout::PaneId;
use crate::session::{ConnectionState, Role, SessionUpdate, ViewMode};
use crate::session_layout::{Effect, IntentCtx, SessionLayout};
use crate::{ClipboardKind, InputEvent, MouseInput, MouseInputKind, PaneInput};

const NONE: Modifiers = Modifiers::NONE;

/// How the scripted session daemon answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Daemon {
    /// A document after every intent, whatever it changed.
    EveryIntent,
    /// `Applied` at the current revision, and no document, for an intent
    /// that changes nothing.
    ChangesOnly,
}

const BOTH: [Daemon; 2] = [Daemon::EveryIntent, Daemon::ChangesOnly];

/// A session window on a session of two panes side by side (`a` left, `b`
/// right and focused) or, with `three`, `b` split above a focused `c`;
/// each pane has a mirror whose input is recorded.
struct Fx {
    w: TerminalWindow,
    host: TestHost,
    link: FakeLink,
    l: SessionLayout,
    rev: u64,
    daemon: Daemon,
    /// Intents the scripted daemon has answered.
    answered: usize,
    panes: Vec<PaneId>,
    mirrors: Vec<(PaneId, Arc<Typed>, PaneInput)>,
}

impl Fx {
    fn new(daemon: Daemon, follow: bool) -> Self {
        Self::build(daemon, follow, Role::ReadWrite, ViewMode::Follow, false)
    }

    fn build(daemon: Daemon, follow: bool, role: Role, view: ViewMode, three: bool) -> Self {
        let link = FakeLink::default();
        link.with(|s| {
            s.info = Some(info(
                role,
                view,
                ConnectionState::Connected { screen_mode: false },
            ));
        });
        let mut c = Config::default();
        c.window.padding = 0;
        c.splits.focus_follows_mouse = follow;
        let (mut w, mut host) = window_with(c, &link);
        let (mut l, a, b) = split_layout();
        let mut panes = vec![a, b];
        if three {
            let fx = ctx_apply(
                &mut l,
                &Intent::Split {
                    pane: wp(b),
                    axis: Axis::Vertical,
                    launch: Launch {
                        profile: None,
                        cwd: None,
                        argv: None,
                    },
                },
            );
            let c = fx
                .iter()
                .find_map(|e| match e {
                    Effect::Spawn { pane, .. } => Some(*pane),
                    _ => None,
                })
                .expect("a third pane");
            panes.push(c);
        }
        link.push(layout_update(l.clone(), 1));
        link.push(SessionUpdate::Size {
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
        });
        let mirrors = panes
            .iter()
            .map(|p| {
                let (typed, input) = typed_mirror(&link, *p);
                (*p, typed, input)
            })
            .collect();
        w.on_wake(&mut host, Instant::now());
        let f = Self {
            w,
            host,
            link,
            l,
            rev: 1,
            daemon,
            answered: 0,
            panes,
            mirrors,
        };
        assert_eq!(f.focused(), *f.panes.last().unwrap());
        f
    }

    fn frame(&mut self) {
        self.w.on_wake(&mut self.host, Instant::now());
    }

    fn focused(&self) -> PaneId {
        self.w.focused_pane()
    }

    /// The program of `pane` prints `bytes`.
    fn feed(&mut self, pane: PaneId, bytes: &[u8]) {
        let (_, _, input) = self
            .mirrors
            .iter_mut()
            .find(|(p, _, _)| *p == pane)
            .expect("a mirror");
        input.feed(bytes);
        self.frame();
    }

    /// What `pane`'s program was sent since the last look.
    fn got(&self, pane: PaneId) -> Vec<u8> {
        let (_, typed, _) = self
            .mirrors
            .iter()
            .find(|(p, _, _)| *p == pane)
            .expect("a mirror");
        typed.take()
    }

    /// The cell `(col, row)` of `pane`, `dx` pixels into it.
    fn at(&self, pane: PaneId, col: u16, row: u16, dx: f64) -> (f64, f64) {
        let g = self.w.pane_geometry(pane).expect("the pane is laid out");
        let r = g.cell_rect(g.first.0 + col, g.first.1 + row);
        (
            f64::from(r[0]) + dx,
            f64::from(r[1]) + f64::from(r[3]) / 2.0,
        )
    }

    fn event(&mut self, kind: MouseInputKind, (x, y): (f64, f64), clicks: u8) {
        self.w.handle_input(
            &mut self.host,
            InputEvent::Mouse(MouseInput {
                kind,
                x,
                y,
                mods: NONE,
                clicks,
            }),
        );
    }

    fn motion(&mut self, at: (f64, f64)) {
        self.event(MouseInputKind::Motion, at, 0);
    }

    fn click(&mut self, at: (f64, f64), clicks: u8) {
        self.event(MouseInputKind::Press(MouseButton::Left), at, clicks);
        self.event(MouseInputKind::Release(MouseButton::Left), at, 1);
    }

    /// A press at `from`, a drag to `to` and the release there.
    fn drag(&mut self, from: (f64, f64), to: (f64, f64)) {
        self.event(MouseInputKind::Press(MouseButton::Left), from, 1);
        self.motion(to);
        self.event(MouseInputKind::Release(MouseButton::Left), to, 1);
    }

    /// The panes the window asked the session daemon to focus, in order.
    fn focus_intents(&self) -> Vec<PaneId> {
        self.link
            .intents()
            .into_iter()
            .filter_map(|i| match i {
                Intent::FocusPane { pane } => Some(PaneId(pane.0)),
                _ => None,
            })
            .collect()
    }

    /// The scripted daemon answers every intent not yet answered, as its
    /// kind does, and the window takes the answers.
    fn answer(&mut self) {
        let sent = self.link.with(|s| s.intents.clone());
        for (id, i) in sent.into_iter().skip(self.answered) {
            self.answered += 1;
            let before = (self.l.active_tab(), self.l.focused_pane());
            let running = |_: PaneId| None;
            let jobs = |_: PaneId| None;
            let ctx = IntentCtx {
                cols: 80,
                rows: 24,
                now_ms: 0,
                program_running: &running,
                jobs: &jobs,
            };
            if self.l.apply(&i, &ctx).is_err() {
                self.link.push(SessionUpdate::IntentResult {
                    id,
                    outcome: IntentOutcome::Stale,
                });
                continue;
            }
            let changed = (self.l.active_tab(), self.l.focused_pane()) != before;
            if self.daemon == Daemon::EveryIntent || changed {
                self.rev += 1;
                self.link.push(SessionUpdate::IntentResult {
                    id,
                    outcome: IntentOutcome::Applied { rev: self.rev },
                });
                self.link.push(layout_update(self.l.clone(), self.rev));
            } else {
                self.link.push(SessionUpdate::IntentResult {
                    id,
                    outcome: IntentOutcome::Applied { rev: self.rev },
                });
            }
        }
        self.frame();
    }

    /// The daemon answers the last intent with `outcome` (and nothing
    /// else).
    fn answer_last(&mut self, outcome: IntentOutcome) {
        let id = self.link.last_id();
        self.answered = self.link.with(|s| s.intents.len());
        self.link.push(SessionUpdate::IntentResult { id, outcome });
        self.frame();
    }

    /// The focus moves to `pane` from elsewhere (another window of the
    /// session, a key there): only its document arrives here.
    fn focus_elsewhere(&mut self, pane: PaneId) {
        ctx_apply(&mut self.l, &Intent::FocusPane { pane: wp(pane) });
        self.rev += 1;
        self.link.push(layout_update(self.l.clone(), self.rev));
        self.frame();
    }
}

/// Broken, a drag in a pane without the focus would wait for the daemon's
/// document before it selected, lose its drag when the document arrived,
/// or copy the text of the pane that had the focus.
#[test]
fn a_drag_in_an_unfocused_pane_selects_before_the_document_and_copies_that_pane() {
    for d in BOTH {
        let mut f = Fx::new(d, false);
        let (a, b) = (f.panes[0], f.panes[1]);
        f.feed(a, b"left side");
        f.feed(b, b"right side");
        f.event(
            MouseInputKind::Press(MouseButton::Left),
            f.at(a, 0, 0, 1.0),
            1,
        );
        assert_eq!(f.focus_intents(), [a], "{d:?}");
        assert_eq!(f.focused(), b, "{d:?}: not before the document");
        f.motion(f.at(a, 3, 0, 9.0));
        assert!(f.w.pane_selection(a).is_some(), "{d:?}");
        assert_eq!(f.w.mouse.selecting, Some(a), "{d:?}");
        f.answer();
        assert_eq!(f.focused(), a, "{d:?}");
        assert_eq!(f.w.mouse.selecting, Some(a), "{d:?}: the drag goes on");
        f.event(
            MouseInputKind::Release(MouseButton::Left),
            f.at(a, 3, 0, 9.0),
            1,
        );
        assert!(
            f.host
                .clipboard
                .contains(&(ClipboardKind::Primary, "left".to_owned())),
            "{d:?}: {:?}",
            f.host.clipboard
        );
        assert_eq!(f.w.selection_text().as_deref(), Some("left"), "{d:?}");
        assert_eq!(f.focus_intents(), [a], "{d:?}");
    }
}

/// Broken, a program in a session pane that asked for focus reports would
/// get each report twice (the window's own through the pane's input, and
/// the daemon's), or the window would write them for an independent view,
/// whose focus the daemon does not report.
#[test]
fn the_session_daemon_reports_focus_and_a_session_window_writes_none() {
    for d in BOTH {
        let mut f = Fx::new(d, true);
        let (a, b) = (f.panes[0], f.panes[1]);
        for p in [a, b] {
            f.feed(p, b"\x1b[?1004h");
        }
        f.click(f.at(a, 2, 2, 1.0), 1);
        f.answer();
        assert_eq!(f.focused(), a, "{d:?}");
        f.motion(f.at(b, 2, 2, 1.0));
        f.motion(f.at(b, 2, 2, 3.0));
        f.answer();
        assert_eq!(f.focused(), b, "{d:?}");
        f.w.handle_input(&mut f.host, InputEvent::Focus(false));
        f.w.handle_input(&mut f.host, InputEvent::Focus(true));
        assert!(f.got(a).is_empty(), "{d:?}");
        assert!(f.got(b).is_empty(), "{d:?}");
    }
    // An independent view: its own focus, which the session daemon never
    // reports to a program; the window does not either.
    let mut f = Fx::build(
        Daemon::EveryIntent,
        false,
        Role::ReadWrite,
        ViewMode::Independent,
        false,
    );
    let (a, b) = (f.panes[0], f.panes[1]);
    for p in [a, b] {
        f.feed(p, b"\x1b[?1004h");
    }
    f.click(f.at(a, 2, 2, 1.0), 1);
    assert_eq!(f.focused(), a);
    assert!(f.got(a).is_empty());
    assert!(f.got(b).is_empty());
}

/// Broken, every press of a double-click made before the document would
/// send its own focus intent.
#[test]
fn a_double_click_before_the_document_sends_one_intent() {
    for d in BOTH {
        let mut f = Fx::new(d, false);
        let a = f.panes[0];
        f.feed(a, b"left side");
        let at = f.at(a, 1, 0, 2.0);
        f.click(at, 1);
        f.click(at, 2);
        assert_eq!(f.focus_intents(), [a], "{d:?}");
        f.answer();
        assert_eq!(f.focused(), a, "{d:?}");
        assert_eq!(f.w.selection_text().as_deref(), Some("left"), "{d:?}");
    }
}

/// Broken, a session window would send one focus intent per pointer event
/// until the document came back (dozens for one sweep), or lose the pane
/// the pointer went on to meanwhile.
#[test]
fn one_intent_per_pane_and_the_next_pane_waits_its_turn() {
    for d in BOTH {
        let mut f = Fx::build(d, true, Role::ReadWrite, ViewMode::Follow, true);
        let (a, b, c) = (f.panes[0], f.panes[1], f.panes[2]);
        assert_eq!(f.focused(), c);
        for dx in [1.0, 2.0, 3.0, 4.0, 5.0, 6.0] {
            f.motion(f.at(a, 2, 2, dx));
        }
        assert_eq!(f.focus_intents(), [a], "{d:?}");
        f.motion(f.at(b, 2, 2, 1.0));
        f.motion(f.at(b, 2, 2, 2.0));
        assert_eq!(f.focus_intents(), [a], "{d:?}: b waits");
        f.answer();
        assert_eq!(f.focus_intents(), [a, b], "{d:?}: b is asked now");
        f.answer();
        assert_eq!(f.focused(), b, "{d:?}");
    }
}

/// Broken, the answer of a newer session daemon to a focus change of
/// nothing (`Applied` at the revision the window has, no document) would
/// leave the pointer's request on its way, and the pointer could not
/// focus again until it timed out.
#[test]
fn applied_at_the_current_revision_ends_the_wait() {
    let mut f = Fx::new(Daemon::ChangesOnly, true);
    let (a, b) = (f.panes[0], f.panes[1]);
    for dx in [1.0, 2.0, 3.0] {
        f.motion(f.at(a, 2, 2, dx));
    }
    assert_eq!(f.focus_intents(), [a]);
    f.answer_last(IntentOutcome::Applied { rev: 1 });
    assert_eq!(f.focused(), b);
    f.motion(f.at(a, 2, 2, 4.0));
    assert_eq!(f.focus_intents(), [a, a]);
}

/// Broken, a refused focus change the pointer asked for would show a
/// banner (one per pointer movement over a pane), or keep the next
/// request from being sent.
#[test]
fn a_refused_pointer_intent_shows_nothing() {
    for outcome in [
        IntentOutcome::Failed("no".into()),
        IntentOutcome::Forbidden,
        IntentOutcome::Limited,
        IntentOutcome::Stale,
    ] {
        let mut f = Fx::new(Daemon::EveryIntent, true);
        let (a, b) = (f.panes[0], f.panes[1]);
        f.click(f.at(a, 2, 2, 1.0), 1);
        assert_eq!(f.focus_intents(), [a]);
        f.answer_last(outcome.clone());
        assert_eq!(f.w.banner(), None, "{outcome:?}");
        assert_eq!(f.focused(), b, "{outcome:?}");
        f.motion(f.at(a, 2, 2, 5.0));
        assert_eq!(f.focus_intents(), [a, a], "{outcome:?}");
    }
}

/// Broken, a refused focus change would drop the selection the press made
/// in its pane, or Copy would take that selection instead of the focused
/// pane's.
#[test]
fn a_refused_focus_keeps_the_selection_and_copy_takes_the_focused_panes() {
    let mut f = Fx::new(Daemon::EveryIntent, false);
    let (a, b) = (f.panes[0], f.panes[1]);
    f.feed(a, b"left side");
    f.feed(b, b"right side");
    f.click(f.at(b, 1, 0, 2.0), 2);
    assert_eq!(f.w.selection_text().as_deref(), Some("right"));
    f.drag(f.at(a, 0, 0, 1.0), f.at(a, 3, 0, 9.0));
    assert!(
        f.host
            .clipboard
            .contains(&(ClipboardKind::Primary, "left".to_owned()))
    );
    f.answer_last(IntentOutcome::Forbidden);
    assert_eq!(f.focused(), b);
    assert!(f.w.pane_selection(a).is_some());
    f.w.perform(&mut f.host, &ActionRef::parse("copy").unwrap())
        .unwrap();
    assert_eq!(
        f.host.clipboard.last(),
        Some(&(ClipboardKind::Clipboard, "right".to_owned()))
    );
}

/// Broken, a document that moved the focus away from the pane the pointer
/// asked for (another window of the session, a key there) would be undone
/// by the next twitch of the pointer.
#[test]
fn a_document_that_moves_the_focus_elsewhere_makes_the_pointer_wait_for_travel() {
    for d in BOTH {
        let mut f = Fx::build(d, true, Role::ReadWrite, ViewMode::Follow, true);
        let (a, b) = (f.panes[0], f.panes[1]);
        let p = f.at(a, 2, 2, 1.0);
        f.motion(p);
        let p = (p.0 + 1.0, p.1);
        f.motion(p);
        assert_eq!(f.focus_intents(), [a], "{d:?}");
        f.focus_elsewhere(b);
        assert_eq!(f.focused(), b, "{d:?}");
        f.motion(p);
        f.motion((p.0 + 3.0, p.1));
        assert_eq!(f.focus_intents(), [a], "{d:?}: 3 pixels");
        f.motion((p.0 + 20.0, p.1));
        assert_eq!(f.focus_intents(), [a, a], "{d:?}: 20 pixels");
    }
}

/// Broken, an independent view would ask the daemon to move the session's
/// focus (every other window's too), or wait for a document that never
/// comes for its own focus.
#[test]
fn an_independent_view_focuses_and_selects_locally() {
    let mut f = Fx::build(
        Daemon::EveryIntent,
        false,
        Role::ReadWrite,
        ViewMode::Independent,
        false,
    );
    let a = f.panes[0];
    f.feed(a, b"left side");
    f.drag(f.at(a, 0, 0, 1.0), f.at(a, 3, 0, 9.0));
    assert_eq!(f.focused(), a);
    assert_eq!(f.w.selection_text().as_deref(), Some("left"));
    assert!(f.focus_intents().is_empty());
    assert_eq!(f.link.with(|s| s.independent.last().map(|x| x.1)), Some(a));
    // The pointer moving into `b` focuses it here, with the setting on.
    let mut f = Fx::build(
        Daemon::EveryIntent,
        true,
        Role::ReadWrite,
        ViewMode::Independent,
        false,
    );
    let (a, b) = (f.panes[0], f.panes[1]);
    f.motion(f.at(a, 2, 2, 1.0));
    f.motion(f.at(a, 2, 2, 2.0));
    assert_eq!(f.focused(), a);
    f.motion(f.at(b, 2, 2, 1.0));
    assert_eq!(f.focused(), b);
    assert!(f.focus_intents().is_empty());
}

/// Broken, a window attached read-only could not select in a pane without
/// the focus (its focus is its own: nothing to ask the daemon for).
#[test]
fn a_read_only_view_selects_in_an_unfocused_pane() {
    let mut f = Fx::build(
        Daemon::EveryIntent,
        false,
        Role::ReadOnly,
        ViewMode::Follow,
        false,
    );
    let a = f.panes[0];
    f.feed(a, b"left side");
    f.drag(f.at(a, 0, 0, 1.0), f.at(a, 3, 0, 9.0));
    assert_eq!(f.focused(), a);
    assert_eq!(f.w.selection_text().as_deref(), Some("left"));
    assert!(f.focus_intents().is_empty());
}
