//! A session window smaller than its session: the part it shows follows
//! the focused pane's cursor, and cells and pixels map onto each other
//! from wherever that part starts. No display: the window's geometry
//! alone.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::{ActionRef, Config};
use crabitty_render::SurfaceSize;
use crabitty_session_proto::intent::{Axis, Intent, Launch, SizePolicy};
use crabitty_text::Scale;
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::input::{Modifiers, MouseButton};
use crabitty_vt_core::{Size, Terminal};

use super::TerminalWindow;
use super::model::{wp, wt};
use super::session::Follow;
use super::session_tests::{FakeLink, NoWake, TestHost, layout_update, split_layout, window_with};
use crate::layout::{PaneId, Rect};
use crate::session::SessionUpdate;
use crate::session_layout::{CellRect, Effect, IntentCtx, SessionLayout};
use crate::{InputEvent, MouseInput, MouseInputKind, Pane, PaneInput, PaneSource, WinSize};

/// Window padding of these tests, in logical pixels: not zero, so that the
/// session's first cell is not at the content area's corner.
const PAD: u16 = 4;

/// What a pane's program was sent.
#[derive(Debug, Default)]
struct Rec(Mutex<Vec<u8>>);

impl PaneSource for Rec {
    fn write(&self, bytes: Vec<u8>) {
        self.0.lock().unwrap().extend(bytes);
    }
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Mirror
    }
    fn owns_geometry(&self) -> bool {
        false
    }
}

fn apply(l: &mut SessionLayout, i: &Intent, size: (u16, u16)) -> Vec<Effect> {
    let running = |_: PaneId| None;
    let jobs = |_: PaneId| None;
    let ctx = IntentCtx {
        cols: size.0,
        rows: size.1,
        now_ms: 0,
        program_running: &running,
        jobs: &jobs,
    };
    l.apply(i, &ctx).expect("the intent applies")
}

fn intersect(a: CellRect, b: CellRect) -> Option<CellRect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.cols).min(b.x + b.cols);
    let y1 = (a.y + a.rows).min(b.y + b.rows);
    (x1 > x0 && y1 > y0).then(|| CellRect {
        x: x0,
        y: y0,
        cols: x1 - x0,
        rows: y1 - y0,
    })
}

/// The rule for one axis, said on its own: a view of `c` cells at `o` in a
/// session of `s` cells, asked to show the cell `k`, moves the least that
/// does and stays in the session.
fn axis(o: u16, k: u16, c: u16, s: u16) -> u16 {
    let last = s.saturating_sub(c);
    let o = o.min(last);
    let o = if k < o {
        k
    } else if k >= o + c {
        k + 1 - c
    } else {
        o
    };
    o.min(last)
}

fn rule(o: (u16, u16), k: (u16, u16), c: (u16, u16), s: (u16, u16)) -> (u16, u16) {
    (axis(o.0, k.0, c.0, s.0), axis(o.1, k.1, c.1, s.1))
}

fn inside(r: Rect, outer: Rect) -> bool {
    r[0] >= outer[0]
        && r[1] >= outer[1]
        && r[0] + r[2] <= outer[0] + outer[2]
        && r[1] + r[3] <= outer[1] + outer[3]
}

fn surface(width: u32, height: u32) -> SurfaceSize {
    SurfaceSize {
        width,
        height,
        scale: Scale(1.0),
    }
}

/// A session window on a session of two panes side by side (left `a`,
/// right `b`, `b` focused), each with a mirror of its own size.
struct Fx {
    w: TerminalWindow,
    host: TestHost,
    link: FakeLink,
    l: SessionLayout,
    rev: u64,
    a: PaneId,
    b: PaneId,
    inputs: Vec<(PaneId, PaneInput, Arc<Rec>)>,
    size: (u16, u16),
}

impl Fx {
    /// A session of the size `size` gives for the window's room in cells.
    fn sized(size: impl FnOnce((u16, u16)) -> (u16, u16)) -> Self {
        let link = FakeLink::default();
        let mut c = Config::default();
        c.window.padding = PAD;
        let (mut w, mut host) = window_with(c.clone(), &link);
        let size = size(w.available_cells());
        let (l, a, b) = split_layout();
        link.push(layout_update(l.clone(), 1));
        link.push(SessionUpdate::Size {
            cols: size.0,
            rows: size.1,
            policy: SizePolicy::Largest,
        });
        w.on_wake(&mut host, Instant::now());
        let mut inputs = Vec::new();
        for p in [a, b] {
            let r = w
                .model
                .layout()
                .cell_rect_of(p, size.0, size.1)
                .expect("the pane is laid out");
            let rec = Arc::new(Rec::default());
            let (pane, input) = Pane::from_source(
                Terminal::new(crate::apply::engine_config(&c, Size::new(r.cols, r.rows))),
                rec.clone(),
                Arc::new(NoWake),
            );
            link.push(SessionUpdate::PaneAdded {
                pane: p,
                handle: Box::new(pane),
            });
            inputs.push((p, input, rec));
        }
        let mut f = Self {
            w,
            host,
            link,
            l,
            rev: 1,
            a,
            b,
            inputs,
            size,
        };
        f.frame();
        f
    }

    /// A session larger than twice the window's room, both ways.
    fn larger() -> Self {
        Self::sized(|c| (2 * c.0 + 21, 2 * c.1 + 9))
    }

    /// What the window does between two frames, and the frame's own step.
    fn frame(&mut self) {
        self.w.on_wake(&mut self.host, Instant::now());
        self.w.sync_grid();
    }

    /// Output of `pane`'s program, then a frame.
    fn feed(&mut self, pane: PaneId, bytes: &[u8]) {
        let (_, input, _) = self
            .inputs
            .iter_mut()
            .find(|(p, _, _)| *p == pane)
            .expect("a pane with a mirror");
        input.feed(bytes);
        self.frame();
    }

    /// Moves `pane`'s cursor to its cell `(col, row)`.
    fn goto(&mut self, pane: PaneId, col: u16, row: u16) {
        self.feed(pane, format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
    }

    /// What `pane`'s program was sent since the last call.
    fn sent(&self, pane: PaneId) -> String {
        let (_, _, rec) = self
            .inputs
            .iter()
            .find(|(p, _, _)| *p == pane)
            .expect("a pane with a mirror");
        String::from_utf8(std::mem::take(&mut *rec.0.lock().unwrap())).unwrap()
    }

    /// The daemon applied `i`: its layout arrives, and each mirror has the
    /// size of its pane.
    fn intent(&mut self, i: &Intent) {
        apply(&mut self.l, i, self.size);
        self.rev += 1;
        self.fit(self.size);
        self.link.push(layout_update(self.l.clone(), self.rev));
        self.frame();
    }

    /// The session changed size.
    fn resize_session(&mut self, size: (u16, u16)) {
        self.size = size;
        self.fit(size);
        self.link.push(SessionUpdate::Size {
            cols: size.0,
            rows: size.1,
            policy: SizePolicy::Largest,
        });
        self.frame();
    }

    /// Gives each mirror the size its pane has in `self.l` at `size`.
    fn fit(&mut self, size: (u16, u16)) {
        for (p, _, _) in &self.inputs {
            if let Some(r) = self.l.cell_rect_of(*p, size.0, size.1)
                && let Some(pane) = self.w.pane_by_id(*p)
            {
                pane.lock().resize(Size::new(r.cols, r.rows));
            }
        }
    }

    /// Puts the view at `origin` as a press on an edge marker would, so a
    /// test can look at the geometry of any part.
    fn look(&mut self, origin: (u16, u16)) {
        let s = self.w.session.as_mut().expect("a session window");
        s.follow.origin = origin;
        s.follow.manual = true;
        self.frame();
        assert_eq!(self.origin(), origin);
    }

    fn origin(&self) -> (u16, u16) {
        self.w
            .session
            .as_ref()
            .expect("a session window")
            .follow
            .origin
    }

    fn client(&self) -> (u16, u16) {
        self.w.available_cells()
    }

    fn rect(&self, pane: PaneId) -> CellRect {
        self.w
            .model
            .layout()
            .cell_rect_of(pane, self.size.0, self.size.1)
            .expect("the pane is laid out")
    }

    /// The session cell of the focused pane's cursor.
    fn cursor_cell(&self) -> (u16, u16) {
        let p = self.w.focused_pane();
        let c = self.w.pane_by_id(p).unwrap().lock().cursor();
        let r = self.rect(p);
        (r.x + c.col, r.y + c.row)
    }

    /// Whether the session cell `k` is in the part shown.
    fn sees(&self, k: (u16, u16)) -> bool {
        let v = self.w.session_part().expect("the window shows a part");
        v.x <= k.0 && k.0 < v.x + v.cols && v.y <= k.1 && k.1 < v.y + v.rows
    }

    /// The focused pane's cursor is in the part shown: in cells, and as a
    /// cell of the pane's geometry that lies in the content area and maps
    /// back to itself.
    fn cursor_is_shown(&self) {
        let v = self.w.session_part().expect("the window shows a part");
        assert!(
            v.x + v.cols <= self.size.0 && v.y + v.rows <= self.size.1,
            "{v:?} leaves the session {:?}",
            self.size
        );
        let k = self.cursor_cell();
        assert!(self.sees(k), "cursor {k:?} outside {v:?}");
        let p = self.w.focused_pane();
        let c = self.w.pane_by_id(p).unwrap().lock().cursor();
        let g = self.w.pane_geometry(p).expect("the focused pane is drawn");
        let cell = g.cell_rect(c.col, c.row);
        assert!(inside(cell, self.w.content_bounds()), "{cell:?}");
        let hit = g.cell_at(f64::from(cell[0]) + 0.5, f64::from(cell[1]) + 0.5);
        assert_eq!((hit.col, hit.row), (c.col, c.row));
    }

    fn mouse(&mut self, kind: MouseInputKind, x: f64, y: f64) {
        self.w.handle_input(
            &mut self.host,
            InputEvent::Mouse(MouseInput {
                kind,
                x,
                y,
                mods: Modifiers::NONE,
                clicks: 1,
            }),
        );
    }

    fn press(&mut self, x: f64, y: f64) {
        self.mouse(MouseInputKind::Press(MouseButton::Left), x, y);
    }

    fn release(&mut self, x: f64, y: f64) {
        self.mouse(MouseInputKind::Release(MouseButton::Left), x, y);
    }

    fn run(&mut self, action: &str) {
        self.w
            .perform(&mut self.host, &ActionRef::parse(action).unwrap())
            .unwrap();
        self.frame();
    }

    /// The pixel in the middle of each edge of the content area: left,
    /// top, right, bottom.
    fn edges(&self) -> [(f64, f64); 4] {
        let b = self.w.content_bounds().map(f64::from);
        let (mx, my) = (b[0] + b[2] / 2.0, b[1] + b[3] / 2.0);
        [
            (b[0], my),
            (mx, b[1]),
            (b[0] + b[2] - 1.0, my),
            (mx, b[1] + b[3] - 1.0),
        ]
    }
}

/// A session that fits is laid out as it always was: from its first cell,
/// no pane in part, nothing remembered.
#[test]
fn a_session_that_fits_is_drawn_from_its_first_cell() {
    for size in [
        (|c: (u16, u16)| (c.0 - 3, c.1 - 2)) as fn((u16, u16)) -> (u16, u16),
        |c| c,
    ] {
        let mut f = Fx::sized(size);
        let rb = f.rect(f.b);
        f.goto(f.b, rb.cols - 1, rb.rows - 1);
        assert_eq!(f.w.session_part(), None);
        assert_eq!(f.w.session.as_ref().unwrap().follow, Follow::default());
        let l = f.w.layout();
        assert!(l.cut.is_empty());
        assert_eq!(l.panes.len(), 2);
        let (ox, oy) = f.w.session_origin();
        let ra = l.rect_of(f.a).unwrap();
        assert_eq!((ra[0], ra[1]), (ox, oy));
        for p in [f.a, f.b] {
            let g = f.w.pane_geometry(p).unwrap();
            let r = f.rect(p);
            assert_eq!(g.first, (0, 0));
            assert_eq!((g.grid.cols, g.grid.rows), (r.cols, r.rows));
        }
        assert_eq!(f.w.session_chrome().len(), f.w.session_letterbox().len());
        // No marker: a press at the content area's edge moves nothing.
        let [left, ..] = f.edges();
        f.press(left.0, left.1);
        f.release(left.0, left.1);
        assert_eq!(f.w.session.as_ref().unwrap().follow, Follow::default());
    }
}

/// One column more than fits: the window shows a part, as wide as its
/// room.
#[test]
fn one_column_too_many_is_a_part() {
    let f = Fx::sized(|c| (c.0 + 1, c.1));
    let c = f.client();
    let v = f.w.session_part().expect("a part");
    assert_eq!((v.cols, v.rows), c);
    f.cursor_is_shown();
}

#[test]
fn the_view_follows_typing_to_the_right_edge_and_new_lines_at_the_bottom() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    f.cursor_is_shown();
    // Typing to the right edge of the right pane.
    f.goto(f.b, 0, 0);
    f.feed(f.b, "x".repeat(usize::from(rb.cols) - 1).as_bytes());
    assert_eq!(f.cursor_cell(), (s.0 - 1, 0));
    assert_eq!(f.origin(), (s.0 - c.0, 0));
    f.cursor_is_shown();
    // New lines down to the bottom and past it.
    f.feed(f.b, "\r\n".repeat(usize::from(rb.rows) + 3).as_bytes());
    assert_eq!(f.cursor_cell(), (rb.x, s.1 - 1));
    assert_eq!(f.origin(), (rb.x, s.1 - c.1));
    f.cursor_is_shown();
    // A cursor that stays in the part moves nothing.
    f.goto(f.b, 3, rb.rows - 2);
    assert_eq!(f.origin(), (rb.x, s.1 - c.1));
    // One cell out, one cell moved: no margin.
    f.goto(f.b, c.0, rb.rows - 2);
    assert_eq!(f.origin(), (rb.x + 1, s.1 - c.1));
    f.goto(f.b, c.0, s.1 - c.1 - 1);
    assert_eq!(f.origin(), (rb.x + 1, s.1 - c.1 - 1));
    f.goto(f.b, 0, s.1 - c.1 - 1);
    assert_eq!(f.origin(), (rb.x, s.1 - c.1 - 1));
    f.cursor_is_shown();
    // Anywhere: the rule, and nothing else.
    let mut o = f.origin();
    for (col, row) in [
        (rb.cols - 1, 0),
        (rb.cols / 2, rb.rows / 2),
        (0, rb.rows - 1),
        (rb.cols - 1, rb.rows - 1),
        (c.0 - 1, c.1 - 1),
        (0, 0),
    ] {
        f.goto(f.b, col, row);
        o = rule(o, (rb.x + col, rb.y + row), c, s);
        assert_eq!(f.origin(), o, "cursor at ({col}, {row})");
        f.cursor_is_shown();
    }
}

#[test]
fn the_view_goes_to_the_pane_that_takes_the_focus() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let (ra, rb) = (f.rect(f.a), f.rect(f.b));
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    // The far pane, its cursor at its first cell.
    f.intent(&Intent::FocusPane { pane: wp(f.a) });
    assert_eq!(f.w.focused_pane(), f.a);
    assert_eq!(f.origin(), (0, 0));
    f.cursor_is_shown();
    // The right pane starts beyond the part: it is not laid out, not
    // drawn, and no point of the window is over it.
    let l = f.w.layout();
    assert_eq!(l.rect_of(f.b), None);
    assert_eq!(f.w.visible_panes(), vec![f.a]);
    assert!(f.w.pane_geometry(f.b).is_none());
    // And back: the least movement that shows its cursor.
    f.intent(&Intent::FocusPane { pane: wp(f.b) });
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    f.cursor_is_shown();
    // A pane that shows no cursor: its first cell is brought into view,
    // not the place of the cursor it hides.
    f.feed(f.a, b"\x1b[?25l");
    f.goto(f.a, ra.cols - 1, ra.rows - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1), "not the focused pane");
    f.intent(&Intent::FocusPane { pane: wp(f.a) });
    assert_eq!(f.origin(), (0, 0));
    // It stays there while the cursor is hidden, and follows once shown.
    f.goto(f.a, ra.cols - 2, ra.rows - 2);
    assert_eq!(f.origin(), (0, 0));
    f.feed(f.a, b"\x1b[?25h");
    assert_eq!(f.origin(), (ra.cols - 1 - c.0, ra.rows - 1 - c.1));
    f.cursor_is_shown();
}

#[test]
fn a_hidden_cursor_and_history_hold_the_view() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    let far = (s.0 - c.0, s.1 - c.1);
    assert_eq!(f.origin(), far);
    // Hidden by its program.
    f.feed(f.b, b"\x1b[?25l");
    f.goto(f.b, 0, 0);
    assert_eq!(f.origin(), far);
    f.feed(f.b, b"\x1b[?25h");
    assert_eq!(f.origin(), (rb.x, 0));
    // The pane shows its history: scrolling moves nothing, and neither
    // does the cursor while the history is shown.
    f.feed(f.b, "line\r\n".repeat(usize::from(rb.rows) + 60).as_bytes());
    let bottom = (rb.x, s.1 - c.1);
    assert_eq!(f.origin(), bottom);
    f.run("scroll_page_up");
    assert!(f.w.panes[&f.b].scroll_top.is_some(), "history is shown");
    assert_eq!(f.origin(), bottom);
    f.run("scroll_line_up");
    assert_eq!(f.origin(), bottom);
    f.goto(f.b, rb.cols - 1, 0);
    assert!(f.w.panes[&f.b].scroll_top.is_some());
    assert_eq!(f.origin(), bottom);
    f.run("scroll_to_bottom");
    assert_eq!(f.origin(), (s.0 - c.0, 0));
    f.cursor_is_shown();
}

#[test]
fn a_resize_keeps_the_part_in_the_session_and_the_cursor_in_the_part() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    // The session shrinks: the part would reach past its new end.
    // The origin is first brought back into the session, then the rule
    // is applied once, to wherever the pane's new size left its cursor.
    let before = f.origin();
    let s = (s.0 - 10, s.1 - 4);
    f.resize_session(s);
    assert!(before.0 > s.0 - c.0 && before.1 > s.1 - c.1);
    assert_eq!(f.origin(), rule(before, f.cursor_cell(), c, s));
    f.cursor_is_shown();
    let rb = f.rect(f.b);
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    // It grows.
    let before = f.origin();
    let s = (s.0 + 30, s.1 + 12);
    f.resize_session(s);
    assert_eq!(f.origin(), rule(before, f.cursor_cell(), c, s));
    f.cursor_is_shown();
    let rb = f.rect(f.b);
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    // The window shrinks.
    f.w.surface_changed(&mut f.host, surface(640, 420));
    f.frame();
    let small = f.client();
    assert!(small.0 < c.0 && small.1 < c.1);
    assert_eq!(f.origin(), (s.0 - small.0, s.1 - small.1));
    f.cursor_is_shown();
    // The window grows until the session fits: drawn from its first cell.
    let (cw, ch) = f.w.cell_px();
    f.w.surface_changed(
        &mut f.host,
        surface((u32::from(s.0) + 4) * cw, (u32::from(s.1) + 12) * ch),
    );
    f.frame();
    assert_eq!(f.w.session_part(), None);
    assert_eq!(f.w.session.as_ref().unwrap().follow, Follow::default());
    assert!(f.w.layout().cut.is_empty());
    assert_eq!(f.w.pane_geometry(f.b).unwrap().first, (0, 0));
    // And smaller again.
    f.w.surface_changed(&mut f.host, surface(1000, 700));
    f.frame();
    assert_eq!(f.client(), c);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    f.cursor_is_shown();
}

#[test]
fn zoom_and_unzoom() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let tab = f.l.active_tab().unwrap();
    f.goto(f.b, 0, 0);
    // Zoomed, the pane fills the session.
    f.intent(&Intent::ToggleZoom { tab: wt(tab) });
    assert_eq!(
        f.rect(f.b),
        CellRect {
            x: 0,
            y: 0,
            cols: s.0,
            rows: s.1
        }
    );
    f.cursor_is_shown();
    f.goto(f.b, s.0 - 1, s.1 - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    f.cursor_is_shown();
    let l = f.w.layout();
    assert_eq!(l.panes.len(), 1);
    assert!(l.dividers.is_empty());
    assert_eq!(
        l.cut_of(f.b),
        Some(CellRect {
            x: s.0 - c.0,
            y: s.1 - c.1,
            cols: c.0,
            rows: c.1
        })
    );
    f.goto(f.b, 2, 1);
    assert_eq!(f.origin(), (2, 1));
    // Unzoomed, it is the right pane again.
    f.intent(&Intent::ToggleZoom { tab: wt(tab) });
    assert_eq!(f.w.layout().panes.len(), 2);
    f.cursor_is_shown();
    let rb = f.rect(f.b);
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    f.cursor_is_shown();
}

/// Wherever the part starts, a pane's rectangle is that of its cells in
/// the part, a cell's rectangle is where the session's cell is drawn, and
/// a point in a cell maps back to that cell of that pane.
#[test]
fn cells_and_pixels_agree_wherever_the_view_is() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    f.goto(f.b, 0, 0);
    let (cw, ch) = f.w.cell_px();
    let (ox, oy) = f.w.session_origin();
    let content = f.w.content_bounds();
    assert_eq!(
        (ox, oy),
        (content[0] + u32::from(PAD), content[1] + u32::from(PAD))
    );
    for origin in [
        (0, 0),
        (5, 7),
        (rb.x - c.0 / 2, 3),
        (rb.x - 1, s.1 - c.1),
        (s.0 - c.0, s.1 - c.1),
    ] {
        f.look(origin);
        let view = f.w.session_part().unwrap();
        assert_eq!(
            view,
            CellRect {
                x: origin.0,
                y: origin.1,
                cols: c.0,
                rows: c.1
            }
        );
        let area = [ox, oy, u32::from(c.0) * cw, u32::from(c.1) * ch];
        assert!(inside(area, content));
        let l = f.w.layout();
        let mut seen = 0;
        for (p, r) in f.w.model.layout().cell_layout(s.0, s.1) {
            let Some(v) = intersect(r, view) else {
                assert_eq!(l.rect_of(p), None);
                assert!(f.w.pane_geometry(p).is_none());
                continue;
            };
            seen += 1;
            let px = l.rect_of(p).expect("a pane in the part is laid out");
            assert_eq!(
                px,
                [
                    ox + u32::from(v.x - view.x) * cw,
                    oy + u32::from(v.y - view.y) * ch,
                    u32::from(v.cols) * cw,
                    u32::from(v.rows) * ch,
                ]
            );
            assert!(inside(px, area));
            let first = (v.x - r.x, v.y - r.y);
            assert_eq!(
                l.cut_of(p),
                (v != r).then_some(CellRect {
                    x: first.0,
                    y: first.1,
                    cols: v.cols,
                    rows: v.rows
                })
            );
            let g = f.w.pane_geometry(p).unwrap();
            assert_eq!(g.first, first);
            assert_eq!((g.grid.cols, g.grid.rows), (v.cols, v.rows));
            assert_eq!(g.origin, (px[0], px[1]));
            for (col, row) in [
                first,
                (first.0 + v.cols - 1, first.1),
                (first.0, first.1 + v.rows - 1),
                (first.0 + v.cols - 1, first.1 + v.rows - 1),
                (first.0 + v.cols / 2, first.1 + v.rows / 2),
            ] {
                let cell = g.cell_rect(col, row);
                assert_eq!(
                    cell,
                    [
                        ox + u32::from(r.x + col - view.x) * cw,
                        oy + u32::from(r.y + row - view.y) * ch,
                        cw,
                        ch,
                    ]
                );
                for (dx, dy) in [(0, 0), (cw - 1, ch - 1), (cw / 2, ch / 2)] {
                    let (x, y) = (f64::from(cell[0] + dx), f64::from(cell[1] + dy));
                    assert_eq!(l.pane_at(x, y), Some(p));
                    let hit = g.cell_at(x, y);
                    assert_eq!((hit.col, hit.row), (col, row));
                    assert_eq!(
                        hit.pixel,
                        (u32::from(col) * cw + dx, u32::from(row) * ch + dy)
                    );
                }
            }
        }
        assert!(seen > 0);
        // Around the cells shown there is no pane: the padding before the
        // first cell and whatever is left after the last whole one.
        let (x1, y1) = (f64::from(area[0] + area[2]), f64::from(area[1] + area[3]));
        for (x, y) in [
            (f64::from(ox) - 1.0, f64::from(oy) + 5.0),
            (f64::from(ox) + 5.0, f64::from(oy) - 1.0),
            (x1, f64::from(oy) + 5.0),
            (f64::from(ox) + 5.0, y1),
        ] {
            assert_eq!(l.pane_at(x, y), None, "({x}, {y}) at {origin:?}");
        }
        // Dividers lie in the part too.
        for (_, d) in &l.dividers {
            assert!(inside(*d, area), "{d:?}");
        }
    }
    // Both panes and their divider in one part.
    f.look((rb.x - c.0 / 2, 3));
    let l = f.w.layout();
    assert_eq!((l.panes.len(), l.dividers.len()), (2, 1));
}

/// A program that reports the mouse is told the pane's own cell under the
/// pointer, at the first and the last cell shown of a pane cut at its left
/// and top; a press beside the cells is told to no one.
#[test]
fn a_click_reports_the_panes_own_cell() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    f.feed(f.b, b"\x1b[?1000h\x1b[?1006h");
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    let first = (s.0 - c.0 - rb.x, s.1 - c.1);
    assert!(first.0 > 0 && first.1 > 0);
    let (cw, ch) = f.w.cell_px();
    let (ox, oy) = f.w.session_origin();
    let (ox, oy) = (f64::from(ox), f64::from(oy));
    let (w, h) = (
        f64::from(u32::from(c.0) * cw),
        f64::from(u32::from(c.1) * ch),
    );
    assert_eq!(f.sent(f.b), "");
    let before = f.link.intents().len();
    // The first cell shown, at its first pixel that is not within reach
    // of the markers on the left and top edges.
    let view = f.w.session_part().unwrap();
    let [left, top, right, bottom] = f.w.edge_markers(view);
    assert!(right.is_none() && bottom.is_none());
    let (left, top) = (left.unwrap(), top.unwrap());
    let x = ox.max(f64::from(left[0] + left[2]) + 3.0);
    let y = oy.max(f64::from(top[1] + top[3]) + 3.0);
    assert!(x < ox + f64::from(cw) && y < oy + f64::from(ch));
    f.press(x, y);
    f.release(x, y);
    let at = format!("{};{}", first.0 + 1, first.1 + 1);
    assert_eq!(f.sent(f.b), format!("\x1b[<0;{at}M\x1b[<0;{at}m"));
    // The last cell shown, at its last pixel.
    f.press(ox + w - 1.0, oy + h - 1.0);
    f.release(ox + w - 1.0, oy + h - 1.0);
    let at = format!("{};{}", rb.cols, rb.rows);
    assert_eq!(f.sent(f.b), format!("\x1b[<0;{at}M\x1b[<0;{at}m"));
    // One pixel past the last cell, either way: no pane. (The session
    // ends here, so there is no marker either.)
    for (x, y) in [(ox + w, oy + 5.0), (ox + 5.0, oy + h), (ox + w, oy + h)] {
        f.press(x, y);
        f.release(x, y);
    }
    assert_eq!(f.sent(f.b), "");
    assert_eq!(f.sent(f.a), "");
    assert_eq!(f.link.intents().len(), before);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
}

/// A session wider than the window and shorter: a press under its last
/// row, or in the padding before its first cell, reaches no pane.
#[test]
fn a_press_in_the_letterbox_or_the_padding_reaches_no_pane() {
    let mut f = Fx::sized(|c| (2 * c.0 + 21, c.1 - 5));
    let (c, s) = (f.client(), f.size);
    f.intent(&Intent::FocusPane { pane: wp(f.a) });
    for p in [f.a, f.b] {
        f.feed(p, b"\x1b[?1003h\x1b[?1006h");
    }
    assert_eq!(f.origin(), (0, 0));
    assert_eq!(
        f.w.session_part().map(|v| (v.cols, v.rows)),
        Some((c.0, s.1))
    );
    let (cw, ch) = f.w.cell_px();
    let (ox, oy) = f.w.session_origin();
    let under = f64::from(oy + u32::from(s.1) * ch);
    let letterbox = f.w.session_letterbox();
    assert!(
        letterbox
            .iter()
            .any(|r| r[1] == oy + u32::from(s.1) * ch && r[2] > 0 && r[3] > 0),
        "{letterbox:?}"
    );
    let sent_before = f.link.intents().len();
    // Each press, then a drag along the edge and the release, all outside
    // the cells.
    for (x, y, to) in [
        // The letterbox under the session.
        (f64::from(ox) + 5.0, under, (1.0, 0.0)),
        (
            f64::from(ox + u32::from(c.0) * cw / 2),
            under + 3.0,
            (1.0, 1.0),
        ),
        // The padding before the first cell.
        (f64::from(ox) - 1.0, f64::from(oy) + 5.0, (0.0, 1.0)),
        (f64::from(ox) + 5.0, f64::from(oy) - 1.0, (1.0, 0.0)),
    ] {
        let (tx, ty) = (x + to.0, y + to.1);
        assert_eq!(f.w.layout().pane_at(x, y), None);
        assert_eq!(f.w.layout().pane_at(tx, ty), None);
        f.mouse(MouseInputKind::Motion, x, y);
        f.press(x, y);
        f.mouse(MouseInputKind::Motion, tx, ty);
        f.release(tx, ty);
    }
    assert_eq!(f.sent(f.a), "");
    assert_eq!(f.sent(f.b), "");
    assert_eq!(f.link.intents().len(), sent_before);
    assert!(f.w.panes[&f.a].selection.is_none());
    assert_eq!(f.origin(), (0, 0));
    // The last row of the session is still the pane's.
    f.press(f64::from(ox) + 5.0, under - 1.0);
    assert_eq!(f.sent(f.a), format!("\x1b[<0;1;{}M", s.1));
}

/// A selection in a pane cut at its left and top takes the cells under the
/// pointer.
#[test]
fn a_selection_takes_the_cells_under_the_pointer() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    f.goto(f.b, rb.cols - 6, rb.rows - 1);
    f.feed(f.b, b"hello");
    f.goto(f.b, rb.cols - 1, rb.rows - 1);
    assert_eq!(f.origin(), (s.0 - c.0, s.1 - c.1));
    let (cw, ch) = f.w.cell_px();
    let (ox, oy) = f.w.session_origin();
    // The word's cells in the part: columns `c.0 - 6` to `c.0 - 2` of the
    // last row shown.
    let y = f64::from(oy + u32::from(c.1 - 1) * ch + ch / 2);
    let x0 = f64::from(ox + u32::from(c.0 - 6) * cw) + 1.0;
    let x1 = f64::from(ox + u32::from(c.0 - 1) * cw) - 1.0;
    f.press(x0, y);
    f.mouse(MouseInputKind::Motion, x1, y);
    f.release(x1, y);
    assert_eq!(f.w.selection_text().as_deref(), Some("hello"));
}

#[test]
fn a_dragged_divider_goes_to_the_cell_under_the_pointer() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    let tab = f.l.active_tab().unwrap();
    f.goto(f.b, 0, 0);
    let (cw, ch) = f.w.cell_px();
    let (ox, oy) = f.w.session_origin();
    // The divider between the panes, in a part that starts well inside
    // the left pane.
    let origin = (rb.x - c.0 / 2, 3);
    f.look(origin);
    let l = f.w.layout();
    assert_eq!(l.dividers.len(), 1);
    let d = l.dividers[0].1;
    let col = rb.x - 1;
    assert!(d[0] >= ox + u32::from(col - origin.0) * cw);
    assert!(d[0] + d[2] <= ox + u32::from(col + 1 - origin.0) * cw);
    let y = f64::from(d[1] + d[3] / 2);
    f.press(f64::from(d[0]), y);
    // Dragged left to the cell `want` of the session.
    let want = origin.0 + c.0 / 4;
    let cell_x = ox + u32::from(want - origin.0) * cw;
    let x = f64::from(cell_x + cw / 2);
    f.mouse(MouseInputKind::Motion, x, y);
    f.release(x, y);
    let sent = f.link.intents();
    let drag = sent.last().expect("the drag is sent");
    assert_eq!(
        drag,
        &Intent::DragDivider {
            tab: wt(tab),
            path: vec![],
            pos: want,
        }
    );
    // The daemon's answer puts the divider under the pointer.
    let drag = drag.clone();
    f.intent(&drag);
    assert_eq!(f.l.cell_dividers(s.0, s.1)[0].1.x, want);
    f.look(origin);
    let d = f.w.layout().dividers[0].1;
    assert!(d[0] >= cell_x && d[0] + d[2] <= cell_x + cw, "{d:?}");

    // A divider that lies across: the right pane split in two, one above
    // the other.
    apply(
        &mut f.l,
        &Intent::Split {
            pane: wp(f.b),
            axis: Axis::Vertical,
            launch: Launch {
                profile: None,
                cwd: None,
                argv: None,
            },
        },
        s,
    );
    f.intent(&Intent::FocusPane { pane: wp(f.b) });
    let rb = f.rect(f.b);
    assert!(rb.y == 0 && rb.rows < s.1, "the pane has one below it");
    let origin = (rb.x - 2, rb.rows - c.1 / 2);
    f.look(origin);
    let l = f.w.layout();
    let (path, d) = l
        .dividers
        .iter()
        .find(|(_, d)| d[2] > d[3])
        .expect("the divider across is in the part")
        .clone();
    let row = rb.rows;
    assert!(d[1] >= oy + u32::from(row - origin.1) * ch);
    assert!(d[1] + d[3] <= oy + u32::from(row + 1 - origin.1) * ch);
    let x = f64::from(d[0] + d[2] / 2);
    f.press(x, f64::from(d[1]));
    let want = origin.1 + c.1 / 4;
    let y = f64::from(oy + u32::from(want - origin.1) * ch + ch / 2);
    f.mouse(MouseInputKind::Motion, x, y);
    f.release(x, y);
    assert_eq!(
        f.link.intents().last(),
        Some(&Intent::DragDivider {
            tab: wt(tab),
            path: path.0,
            pos: want,
        })
    );
}

#[test]
fn markers_show_where_the_session_goes_on() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    f.goto(f.b, 0, 0);
    let content = f.w.content_bounds();
    for (origin, want) in [
        ((0, 0), [false, false, true, true]),
        ((5, 0), [true, false, true, true]),
        ((5, 7), [true, true, true, true]),
        ((s.0 - c.0, 7), [true, true, false, true]),
        ((s.0 - c.0, s.1 - c.1), [true, true, false, false]),
    ] {
        f.look(origin);
        let view = f.w.session_part().unwrap();
        let m = f.w.edge_markers(view);
        assert_eq!(m.map(|r| r.is_some()), want, "at {origin:?}");
        for r in m.into_iter().flatten() {
            assert!(inside(r, content) && r[2] > 0 && r[3] > 0, "{r:?}");
        }
        if let Some(r) = m[0] {
            assert_eq!((r[0], r[3]), (content[0], content[3]));
        }
        if let Some(r) = m[1] {
            assert_eq!((r[1], r[2]), (content[1], content[2]));
        }
        if let Some(r) = m[2] {
            assert_eq!(r[0] + r[2], content[0] + content[2]);
        }
        if let Some(r) = m[3] {
            assert_eq!(r[1] + r[3], content[1] + content[3]);
        }
        // Larger both ways: no letterbox, so the frame's items are the
        // markers.
        assert!(f.w.session_letterbox().is_empty());
        assert_eq!(
            f.w.session_chrome().len(),
            want.iter().filter(|w| **w).count()
        );
    }
}

/// A press on an edge marker moves the view half the window's room toward
/// that edge; it is no click in a pane; and the view stays where it was
/// put until the cursor moves or the focus does.
#[test]
fn a_press_on_a_marker_moves_the_view_until_the_cursor_moves() {
    let mut f = Fx::larger();
    let (c, s) = (f.client(), f.size);
    let rb = f.rect(f.b);
    let step = (c.0 / 2, c.1 / 2);
    f.feed(f.b, b"\x1b[?1000h\x1b[?1006h");
    f.goto(f.b, rb.cols - 1, 0);
    f.goto(f.b, 0, 0);
    assert_eq!(f.origin(), (rb.x, 0));
    let [left, top, right, bottom] = f.edges();
    // No marker at the top: the press is not taken, and the view follows
    // as before.
    f.press(top.0, top.1);
    f.release(top.0, top.1);
    assert_eq!(f.origin(), (rb.x, 0));
    assert!(!f.w.session.as_ref().unwrap().follow.manual);
    let _ = f.sent(f.b);
    let before = f.link.intents().len();
    // Down by half the rows.
    f.press(bottom.0, bottom.1);
    f.release(bottom.0, bottom.1);
    assert_eq!(f.origin(), (rb.x, step.1));
    assert!(f.w.session.as_ref().unwrap().follow.manual);
    // Left by half the columns, three times: the cursor is then outside.
    let mut x = rb.x;
    for _ in 0..3 {
        f.press(left.0, left.1);
        f.release(left.0, left.1);
        x = x.saturating_sub(step.0);
        assert_eq!(f.origin(), (x, step.1));
    }
    assert!(!f.sees(f.cursor_cell()), "the cursor is outside the part");
    // None of this was a click in a pane.
    assert_eq!(f.sent(f.b), "");
    assert_eq!(f.sent(f.a), "");
    assert_eq!(f.link.intents().len(), before);
    assert!(f.w.panes[&f.a].selection.is_none() && f.w.panes[&f.b].selection.is_none());
    // It holds: over frames, over output that leaves the cursor where it
    // is, over the cursor hidden and shown again.
    f.frame();
    f.feed(f.b, b"\x1b[1m");
    f.feed(f.b, b"\x1b[?25l");
    f.feed(f.b, b"\x1b[?25h");
    f.feed(f.a, b"left pane\r\n");
    assert_eq!(f.origin(), (x, step.1));
    // The cursor moves: the view follows again, by the least movement.
    f.feed(f.b, b"x");
    assert_eq!(f.cursor_cell(), (rb.x + 1, 0));
    assert_eq!(f.origin(), (rb.x + 2 - c.0, 0));
    assert!(!f.w.session.as_ref().unwrap().follow.manual);
    f.cursor_is_shown();
    // Right, to the session's end and no further; the marker is then gone.
    let mut x = f.origin().0;
    for _ in 0..5 {
        f.press(right.0, right.1);
        f.release(right.0, right.1);
        x = (x + step.0).min(s.0 - c.0);
        assert_eq!(f.origin(), (x, 0));
    }
    assert_eq!(x, s.0 - c.0);
    assert_eq!(f.w.edge_markers(f.w.session_part().unwrap())[2], None);
    // The corner moves both ways.
    f.look((5, 7));
    f.press(right.0, bottom.1);
    f.release(right.0, bottom.1);
    assert_eq!(f.origin(), (5 + step.0, 7 + step.1));
    // The focus moves: the view goes to the pane that took it.
    f.intent(&Intent::FocusPane { pane: wp(f.a) });
    assert!(!f.w.session.as_ref().unwrap().follow.manual);
    f.cursor_is_shown();
    // The left pane's cursor is on its second line.
    assert_eq!(f.origin(), (0, 1));
}
