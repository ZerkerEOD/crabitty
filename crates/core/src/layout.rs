//! Tabs of split panes: identifiers and the split tree
//! (`docs/specs/daily-driver.md` section 3; ADR 0126).
//!
//! The core owns layout. A window holds tabs; a tab holds a binary tree
//! whose leaves are panes and whose inner nodes split their rectangle
//! horizontally or vertically at a ratio. [`SplitTree::layout`] turns the
//! tree into pane rectangles and divider rectangles in physical pixels;
//! the renderer draws them and the shells never see the tree.
//!
//! Rules (spec section 3.3 and our choices recorded there):
//! - a split position is snapped to whole cells of the first child; the
//!   remainder pixels go to the second child, so grids never jitter while
//!   a window is resized;
//! - every pane keeps at least [`LayoutParams::min_cells`]; a split that
//!   would leave either half smaller is refused with
//!   [`LayoutError::TooSmall`];
//! - focus history is kept per tree (most recent first) and decides which
//!   pane takes focus when the focused one is removed;
//! - splitting, removing and moving focus end a zoom.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::session_layout::CellRect;

/// A pane, unique within the process for its lifetime (never reused).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PaneId(pub u64);

/// A tab, unique within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabId(pub u64);

/// A native window, unique within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

/// One counter for every identifier kind: ids are never reused and an id of
/// one kind never equals one of another kind, which keeps logs readable.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Highest id [`reserve_ids_above`] reserves past: ids at or above it (from
/// a file this process's counter never wrote) are not chased, so the
/// counter keeps room and can never wrap.
pub const RESERVE_IDS_MAX: u64 = 1 << 62;

/// Makes every id handed out from now on, of every kind, greater than `n`
/// (a session daemon reserves the ids of its dormant sessions, whose files
/// a reused id would overwrite; remote-sessions spec 5.10). One atomic
/// `fetch_max`; the counter never moves backwards. Returns `false`, and
/// changes nothing, when `n` is at or above [`RESERVE_IDS_MAX`].
pub fn reserve_ids_above(n: u64) -> bool {
    if n >= RESERVE_IDS_MAX {
        return false;
    }
    NEXT_ID.fetch_max(n + 1, Ordering::Relaxed);
    true
}

impl PaneId {
    /// A new process-unique pane id.
    pub fn next() -> Self {
        Self(next_id())
    }
}

impl TabId {
    /// A new process-unique tab id.
    pub fn next() -> Self {
        Self(next_id())
    }
}

impl WindowId {
    /// A new process-unique window id.
    pub fn next() -> Self {
        Self(next_id())
    }
}

/// How a split divides its rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Axis {
    /// Side by side: a divider runs top to bottom (`split_right`).
    Horizontal,
    /// One above the other: a divider runs left to right (`split_down`).
    Vertical,
}

/// A direction for focus moves and resizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Left.
    Left,
    /// Right.
    Right,
    /// Up.
    Up,
    /// Down.
    Down,
}

impl Direction {
    /// Parses `left`, `right`, `up`, `down` (action arguments).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "left" => Self::Left,
            "right" => Self::Right,
            "up" => Self::Up,
            "down" => Self::Down,
            _ => return None,
        })
    }

    /// The axis a move in this direction runs along.
    pub fn axis(self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Up | Self::Down => Axis::Vertical,
        }
    }

    /// Whether the direction points towards larger coordinates.
    fn forward(self) -> bool {
        matches!(self, Self::Right | Self::Down)
    }
}

/// A rectangle in physical pixels: `x, y, width, height`.
pub type Rect = [u32; 4];

/// A node of the split tree.
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    /// A pane.
    Leaf(PaneId),
    /// Two children sharing the rectangle.
    Split {
        /// How the rectangle is divided.
        axis: Axis,
        /// Share of the first child, in `(0, 1)`; snapped to whole cells at
        /// layout time.
        ratio: f32,
        /// Left or top.
        first: Box<Node>,
        /// Right or bottom.
        second: Box<Node>,
    },
}

/// One tab's panes.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitTree {
    root: Node,
    /// The focused pane; always a leaf of `root`.
    focused: PaneId,
    /// The zoomed pane, if any: it alone is laid out, at the tab's full
    /// rectangle; the others keep their grid sizes (no resize storm).
    zoomed: Option<PaneId>,
    /// Focus history, most recent first; only panes of `root`.
    history: Vec<PaneId>,
}

/// Inputs to [`SplitTree::layout`] that come from config and fonts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutParams {
    /// Divider thickness, physical pixels (`splits.divider_width` × scale,
    /// at least 1).
    pub divider: u32,
    /// Cell size, physical pixels, for snapping split positions to cells.
    pub cell: (u32, u32),
    /// Smallest pane, in cells (spec section 3.3: 2 columns × 1 row).
    pub min_cells: (u32, u32),
}

/// The smallest pane (spec section 3.3, our choice: the smallest grid
/// vt-core and DECCOLM handling accept without special cases).
pub const MIN_CELLS: (u32, u32) = (2, 1);

/// The result of [`SplitTree::layout`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// Every visible pane and its rectangle, in tree order.
    pub panes: Vec<(PaneId, Rect)>,
    /// Divider rectangles, with the path of the split they belong to (for
    /// mouse dragging).
    pub dividers: Vec<(SplitPath, Rect)>,
    /// The panes shown in part (a session window smaller than its
    /// session): the first column and row shown and how many columns and
    /// rows, in the pane's own cells. A pane without an entry is shown
    /// whole; empty for every other layout.
    pub cut: Vec<(PaneId, CellRect)>,
}

impl Layout {
    /// The part of `pane` that is shown, when it is not shown whole.
    pub fn cut_of(&self, pane: PaneId) -> Option<CellRect> {
        self.cut.iter().find(|(p, _)| *p == pane).map(|(_, c)| *c)
    }

    /// The rectangle of `pane`, if it is laid out.
    pub fn rect_of(&self, pane: PaneId) -> Option<Rect> {
        self.panes.iter().find(|(p, _)| *p == pane).map(|(_, r)| *r)
    }

    /// The pane containing the surface point `(x, y)`.
    pub fn pane_at(&self, x: f64, y: f64) -> Option<PaneId> {
        self.panes
            .iter()
            .find(|(_, r)| contains(*r, x, y, 0.0))
            .map(|(p, _)| *p)
    }

    /// The divider within `slop` physical pixels of `(x, y)` (the mouse
    /// grabs a divider within 3 logical pixels of it; spec section 3.3).
    pub fn divider_at(&self, x: f64, y: f64, slop: f64) -> Option<&SplitPath> {
        self.dividers
            .iter()
            .find(|(_, r)| contains(*r, x, y, slop))
            .map(|(p, _)| p)
    }
}

fn contains(r: Rect, x: f64, y: f64, slop: f64) -> bool {
    let [rx, ry, rw, rh] = r.map(f64::from);
    x >= rx - slop && x < rx + rw + slop && y >= ry - slop && y < ry + rh + slop
}

/// Addresses an inner node: the child choices from the root (`false` =
/// first, `true` = second).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SplitPath(pub Vec<bool>);

/// Why a layout operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// The pane is not in this tree (or, for a split, the new pane already
    /// is).
    NoSuchPane(PaneId),
    /// The new pane would be smaller than [`LayoutParams::min_cells`].
    TooSmall,
    /// Removing the last pane (the caller closes the tab instead).
    LastPane,
    /// Skeleton: not implemented yet.
    NotImplemented,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchPane(p) => write!(f, "no pane {}", p.0),
            Self::TooSmall => f.write_str("not enough room for another pane"),
            Self::LastPane => f.write_str("the last pane of a tab"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for LayoutError {}

// ------------------------------------------------------------- geometry

/// `(start, length)` of `r` along `axis`.
fn along(r: Rect, axis: Axis) -> (u32, u32) {
    match axis {
        Axis::Horizontal => (r[0], r[2]),
        Axis::Vertical => (r[1], r[3]),
    }
}

/// `r` with its extent along `axis` replaced.
fn with_along(r: Rect, axis: Axis, start: u32, len: u32) -> Rect {
    match axis {
        Axis::Horizontal => [start, r[1], len, r[3]],
        Axis::Vertical => [r[0], start, r[2], len],
    }
}

fn cell_along(params: &LayoutParams, axis: Axis) -> u32 {
    match axis {
        Axis::Horizontal => params.cell.0.max(1),
        Axis::Vertical => params.cell.1.max(1),
    }
}

/// The smallest extent of `node` along `axis`, in physical pixels.
fn min_extent(node: &Node, axis: Axis, params: &LayoutParams) -> u32 {
    match node {
        Node::Leaf(_) => {
            let cells = match axis {
                Axis::Horizontal => params.min_cells.0,
                Axis::Vertical => params.min_cells.1,
            };
            cells.saturating_mul(cell_along(params, axis))
        }
        Node::Split {
            axis: a,
            first,
            second,
            ..
        } => {
            let m1 = min_extent(first, axis, params);
            let m2 = min_extent(second, axis, params);
            if *a == axis {
                m1.saturating_add(params.divider).saturating_add(m2)
            } else {
                m1.max(m2)
            }
        }
    }
}

/// How a split node's rectangle is shared: `(first, divider, second)`.
fn split_rects(
    rect: Rect,
    axis: Axis,
    ratio: f32,
    first: &Node,
    second: &Node,
    params: &LayoutParams,
) -> (Rect, Rect, Rect) {
    let (start, len) = along(rect, axis);
    let divider = params.divider.min(len);
    let avail = len - divider;
    let first_len = first_extent(avail, axis, ratio, first, second, params);
    let second_len = avail - first_len;
    (
        with_along(rect, axis, start, first_len),
        with_along(rect, axis, start + first_len, divider),
        with_along(rect, axis, start + first_len + divider, second_len),
    )
}

/// The first child's extent for `avail` pixels (divider excluded): the
/// ratio snapped to whole cells, then clamped so both children keep their
/// minimum when there is room for both.
fn first_extent(
    avail: u32,
    axis: Axis,
    ratio: f32,
    first: &Node,
    second: &Node,
    params: &LayoutParams,
) -> u32 {
    let cell = cell_along(params, axis);
    let want = f64::from(ratio.clamp(0.0, 1.0)) * f64::from(avail);
    let snapped = ((want / f64::from(cell)).round() * f64::from(cell)) as u32;
    clamp_first(snapped, avail, axis, first, second, params)
}

fn clamp_first(
    len: u32,
    avail: u32,
    axis: Axis,
    first: &Node,
    second: &Node,
    params: &LayoutParams,
) -> u32 {
    let m1 = min_extent(first, axis, params);
    let m2 = min_extent(second, axis, params);
    len.max(m1).min(avail.saturating_sub(m2)).min(avail)
}

/// A ratio in `(0, 1)` for a first child of `first_len` out of `avail`.
fn ratio_for(first_len: u32, avail: u32) -> f32 {
    if avail == 0 {
        return 0.5;
    }
    (f64::from(first_len) / f64::from(avail)).clamp(0.001, 0.999) as f32
}

fn layout_node(
    node: &Node,
    rect: Rect,
    params: &LayoutParams,
    path: &mut Vec<bool>,
    out: &mut Layout,
) {
    match node {
        Node::Leaf(p) => out.panes.push((*p, rect)),
        Node::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let (a, d, b) = split_rects(rect, *axis, *ratio, first, second, params);
            path.push(false);
            layout_node(first, a, params, path, out);
            path.pop();
            out.dividers.push((SplitPath(path.clone()), d));
            path.push(true);
            layout_node(second, b, params, path, out);
            path.pop();
        }
    }
}

/// The rectangle [`layout_node`] gives `pane`, without building the layout.
fn rect_in(node: &Node, rect: Rect, params: &LayoutParams, pane: PaneId) -> Option<Rect> {
    match node {
        Node::Leaf(p) => (*p == pane).then_some(rect),
        Node::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let (a, _, b) = split_rects(rect, *axis, *ratio, first, second, params);
            rect_in(first, a, params, pane).or_else(|| rect_in(second, b, params, pane))
        }
    }
}

// ----------------------------------------------------------------- tree

fn leaves(n: &Node, out: &mut Vec<PaneId>) {
    match n {
        Node::Leaf(p) => out.push(*p),
        Node::Split { first, second, .. } => {
            leaves(first, out);
            leaves(second, out);
        }
    }
}

fn first_leaf(n: &Node) -> PaneId {
    match n {
        Node::Leaf(p) => *p,
        Node::Split { first, .. } => first_leaf(first),
    }
}

/// The path to the leaf `pane`.
fn path_to(n: &Node, pane: PaneId, path: &mut Vec<bool>) -> bool {
    match n {
        Node::Leaf(p) => *p == pane,
        Node::Split { first, second, .. } => {
            path.push(false);
            if path_to(first, pane, path) {
                return true;
            }
            path.pop();
            path.push(true);
            if path_to(second, pane, path) {
                return true;
            }
            path.pop();
            false
        }
    }
}

fn node_at<'a>(mut n: &'a Node, path: &[bool]) -> Option<&'a Node> {
    for &second in path {
        match n {
            Node::Split {
                first, second: s, ..
            } => n = if second { s } else { first },
            Node::Leaf(_) => return None,
        }
    }
    Some(n)
}

fn node_at_mut<'a>(mut n: &'a mut Node, path: &[bool]) -> Option<&'a mut Node> {
    for &second in path {
        match n {
            Node::Split {
                first, second: s, ..
            } => n = if second { s } else { first },
            Node::Leaf(_) => return None,
        }
    }
    Some(n)
}

/// The rectangle of the node at `path` when the root fills `bounds`.
fn rect_at(root: &Node, path: &[bool], bounds: Rect, params: &LayoutParams) -> Option<Rect> {
    let mut n = root;
    let mut rect = bounds;
    for &go_second in path {
        match n {
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (a, _, b) = split_rects(rect, *axis, *ratio, first, second, params);
                if go_second {
                    n = second;
                    rect = b;
                } else {
                    n = first;
                    rect = a;
                }
            }
            Node::Leaf(_) => return None,
        }
    }
    Some(rect)
}

/// Units along `axis` for an even share: a leaf is one; a split along the
/// same axis adds its children's units, a perpendicular one takes the
/// larger.
fn units(n: &Node, axis: Axis) -> u32 {
    match n {
        Node::Leaf(_) => 1,
        Node::Split {
            axis: a,
            first,
            second,
            ..
        } => {
            let (u1, u2) = (units(first, axis), units(second, axis));
            if *a == axis { u1 + u2 } else { u1.max(u2) }
        }
    }
}

fn equalize_node(n: &mut Node) {
    if let Node::Split {
        axis,
        ratio,
        first,
        second,
    } = n
    {
        let (u1, u2) = (units(first, *axis), units(second, *axis));
        *ratio = u1 as f32 / (u1 + u2) as f32;
        equalize_node(first);
        equalize_node(second);
    }
}

fn ratios_ok(n: &Node) -> bool {
    match n {
        Node::Leaf(_) => true,
        Node::Split {
            ratio,
            first,
            second,
            ..
        } => *ratio > 0.0 && *ratio < 1.0 && ratios_ok(first) && ratios_ok(second),
    }
}

impl SplitTree {
    /// A tab with one pane.
    pub fn single(pane: PaneId) -> Self {
        Self {
            root: Node::Leaf(pane),
            focused: pane,
            zoomed: None,
            history: vec![pane],
        }
    }

    /// A tree from its parts (a received layout document, remote-sessions
    /// 5.1): refused unless [`SplitTree::check`] passes. `history` is most
    /// recent first.
    pub fn from_parts(
        root: Node,
        focused: PaneId,
        zoomed: Option<PaneId>,
        history: Vec<PaneId>,
    ) -> Result<Self, String> {
        let t = Self {
            root,
            focused,
            zoomed,
            history,
        };
        t.check()?;
        Ok(t)
    }

    /// The root node.
    pub fn root(&self) -> &Node {
        &self.root
    }

    /// The focus history, most recent first.
    pub fn history(&self) -> &[PaneId] {
        &self.history
    }

    /// The focused pane.
    pub fn focused(&self) -> PaneId {
        self.focused
    }

    /// The zoomed pane.
    pub fn zoomed(&self) -> Option<PaneId> {
        self.zoomed
    }

    /// Every pane, in tree order (left/top first).
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        leaves(&self.root, &mut out);
        out
    }

    /// Whether `pane` is a leaf of this tree.
    pub fn contains(&self, pane: PaneId) -> bool {
        path_to(&self.root, pane, &mut Vec::new())
    }

    /// Number of panes.
    pub fn pane_count(&self) -> usize {
        self.panes().len()
    }

    /// Whether the tree holds exactly one pane (it is never empty).
    pub fn is_single(&self) -> bool {
        matches!(self.root, Node::Leaf(_))
    }

    /// Levels of the tree (a lone leaf is 1), as the session layout
    /// document's validation counts them (remote-sessions 6.4).
    pub fn depth(&self) -> usize {
        fn depth_of(n: &Node) -> usize {
            match n {
                Node::Leaf(_) => 1,
                Node::Split { first, second, .. } => 1 + depth_of(first).max(depth_of(second)),
            }
        }
        depth_of(&self.root)
    }

    /// The split axis of the inner node at `path`, if it is one.
    pub fn axis_at(&self, path: &SplitPath) -> Option<Axis> {
        match node_at(&self.root, &path.0)? {
            Node::Split { axis, .. } => Some(*axis),
            Node::Leaf(_) => None,
        }
    }

    /// Checks the tree's invariants: the focused and zoomed panes are
    /// leaves, every ratio is in `(0, 1)`, no pane appears twice and the
    /// history names only leaves. For tests and debug assertions.
    pub fn check(&self) -> Result<(), String> {
        let panes = self.panes();
        let mut sorted = panes.clone();
        sorted.sort();
        sorted.dedup();
        if sorted.len() != panes.len() {
            return Err(format!("duplicate pane in {panes:?}"));
        }
        if !panes.contains(&self.focused) {
            return Err(format!("focused {:?} not in {panes:?}", self.focused));
        }
        if let Some(z) = self.zoomed
            && !panes.contains(&z)
        {
            return Err(format!("zoomed {z:?} not in {panes:?}"));
        }
        if self.history.iter().any(|p| !panes.contains(p)) {
            return Err(format!("stale history {:?}", self.history));
        }
        let mut history = self.history.clone();
        history.sort();
        history.dedup();
        if history.len() != self.history.len() {
            return Err(format!("duplicate history entry in {:?}", self.history));
        }
        if !ratios_ok(&self.root) {
            return Err("ratio outside (0, 1)".into());
        }
        Ok(())
    }

    /// Splits `at` and puts `new` in the second half (right of or below
    /// `at`); `new` becomes focused; zoom ends. `bounds` is the tab's
    /// rectangle, used for the minimum-size check: each half must keep
    /// [`LayoutParams::min_cells`].
    pub fn split(
        &mut self,
        at: PaneId,
        axis: Axis,
        new: PaneId,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), LayoutError> {
        if self.contains(new) {
            return Err(LayoutError::NoSuchPane(new));
        }
        let mut path = Vec::new();
        if !path_to(&self.root, at, &mut path) {
            return Err(LayoutError::NoSuchPane(at));
        }
        let rect = rect_at(&self.root, &path, bounds, params).ok_or(LayoutError::NoSuchPane(at))?;
        let (_, len) = along(rect, axis);
        let leaf_min = min_extent(&Node::Leaf(at), axis, params);
        if len < leaf_min.saturating_mul(2).saturating_add(params.divider) {
            return Err(LayoutError::TooSmall);
        }
        let node = node_at_mut(&mut self.root, &path).ok_or(LayoutError::NoSuchPane(at))?;
        *node = Node::Split {
            axis,
            ratio: 0.5,
            first: Box::new(Node::Leaf(at)),
            second: Box::new(Node::Leaf(new)),
        };
        self.zoomed = None;
        self.set_focus(new);
        Ok(())
    }

    /// Removes `pane`; its sibling takes the parent's place; focus moves to
    /// the pane that was most recently focused among the remaining, else
    /// the sibling's first leaf. Zoom ends.
    pub fn remove(&mut self, pane: PaneId) -> Result<(), LayoutError> {
        if self.root == Node::Leaf(pane) {
            return Err(LayoutError::LastPane);
        }
        let mut path = Vec::new();
        if !path_to(&self.root, pane, &mut path) {
            return Err(LayoutError::NoSuchPane(pane));
        }
        let leaf_side = path.pop().ok_or(LayoutError::LastPane)?;
        let parent = node_at_mut(&mut self.root, &path).ok_or(LayoutError::NoSuchPane(pane))?;
        let sibling = match std::mem::replace(parent, Node::Leaf(pane)) {
            Node::Split { first, second, .. } => {
                if leaf_side {
                    *first
                } else {
                    *second
                }
            }
            leaf @ Node::Leaf(_) => leaf,
        };
        let sibling_first = first_leaf(&sibling);
        *parent = sibling;
        self.history.retain(|p| *p != pane);
        self.zoomed = None;
        if self.focused == pane {
            let next = self.history.first().copied().unwrap_or(sibling_first);
            self.set_focus(next);
        }
        Ok(())
    }

    /// Puts `new` in the leaf of `old` (parking and restoring;
    /// background-tasks spec 3, 5): the tree's shape and every ratio stay,
    /// so every other pane keeps its rectangle. `new` takes `old`'s place
    /// in the focus history, its focus and its zoom. `new` must not be in
    /// the tree already.
    pub fn replace(&mut self, old: PaneId, new: PaneId) -> Result<(), LayoutError> {
        if self.contains(new) {
            return Err(LayoutError::NoSuchPane(new));
        }
        let mut path = Vec::new();
        if !path_to(&self.root, old, &mut path) {
            return Err(LayoutError::NoSuchPane(old));
        }
        let leaf = node_at_mut(&mut self.root, &path).ok_or(LayoutError::NoSuchPane(old))?;
        *leaf = Node::Leaf(new);
        for p in &mut self.history {
            if *p == old {
                *p = new;
            }
        }
        if self.focused == old {
            self.focused = new;
        }
        if self.zoomed == Some(old) {
            self.zoomed = Some(new);
        }
        Ok(())
    }

    fn set_focus(&mut self, pane: PaneId) {
        self.focused = pane;
        self.history.retain(|p| *p != pane);
        self.history.insert(0, pane);
    }

    /// Moves focus to the nearest pane in `dir` from the focused one
    /// (spec section 3.2): among the panes on that side whose span on the
    /// perpendicular axis overlaps the focused pane's, the nearest edge
    /// wins, then the largest overlap, then the most recently focused, then
    /// the top or left one. Returns the newly focused pane, or `None` at an
    /// edge (no wrap). `layout` must be the unzoomed layout
    /// ([`SplitTree::layout_all`]); a move ends the zoom.
    pub fn focus_direction(&mut self, dir: Direction, layout: &Layout) -> Option<PaneId> {
        let target = self.neighbour(self.focused, dir, layout)?;
        self.zoomed = None;
        self.set_focus(target);
        Some(target)
    }

    /// The pane [`focus_direction`](Self::focus_direction) would move to
    /// from `from` (not necessarily the focused pane), with the same rules;
    /// `None` at an edge or when `from` is not laid out. `layout` must be
    /// the unzoomed layout ([`SplitTree::layout_all`]). Changes nothing.
    pub fn neighbour(&self, from: PaneId, dir: Direction, layout: &Layout) -> Option<PaneId> {
        let f = layout.rect_of(from)?;
        let span = |r: Rect, axis: Axis| {
            let (s, l) = along(r, axis);
            (i64::from(s), i64::from(s) + i64::from(l))
        };
        let (axis, perp) = match dir.axis() {
            Axis::Horizontal => (Axis::Horizontal, Axis::Vertical),
            Axis::Vertical => (Axis::Vertical, Axis::Horizontal),
        };
        let (f0, f1) = span(f, axis);
        let (p0, p1) = span(f, perp);
        let rank = |p: PaneId| {
            self.history
                .iter()
                .position(|h| *h == p)
                .unwrap_or(usize::MAX)
        };
        let best = layout
            .panes
            .iter()
            .filter(|(p, _)| *p != from)
            .filter_map(|(p, r)| {
                let (c0, c1) = span(*r, axis);
                let distance = if dir.forward() { c0 - f1 } else { f0 - c1 };
                if distance < 0 {
                    return None;
                }
                let (q0, q1) = span(*r, perp);
                let overlap = q1.min(p1) - q0.max(p0);
                (overlap > 0).then_some((distance, -overlap, rank(*p), q0, *p))
            })
            .min()?;
        Some(best.4)
    }

    /// Two panes change places (`swap_pane`): the tree's shape and every
    /// ratio stay, so each pane takes the other's rectangle. The focus
    /// stays on the same pane (it moves with it) and the focus history is
    /// unchanged; a zoom ends. Swapping a pane with itself changes nothing.
    pub fn swap(&mut self, a: PaneId, b: PaneId) -> Result<(), LayoutError> {
        let mut pa = Vec::new();
        if !path_to(&self.root, a, &mut pa) {
            return Err(LayoutError::NoSuchPane(a));
        }
        let mut pb = Vec::new();
        if !path_to(&self.root, b, &mut pb) {
            return Err(LayoutError::NoSuchPane(b));
        }
        if a == b {
            return Ok(());
        }
        if let Some(Node::Leaf(p)) = node_at_mut(&mut self.root, &pa) {
            *p = b;
        }
        if let Some(Node::Leaf(p)) = node_at_mut(&mut self.root, &pb) {
            *p = a;
        }
        self.zoomed = None;
        Ok(())
    }

    /// Focuses `pane`. Moving focus to another pane ends a zoom.
    pub fn focus(&mut self, pane: PaneId) -> Result<(), LayoutError> {
        if !self.contains(pane) {
            return Err(LayoutError::NoSuchPane(pane));
        }
        if pane != self.focused {
            self.zoomed = None;
        }
        self.set_focus(pane);
        Ok(())
    }

    /// Focuses the next (`forward`) or previous pane in tree order,
    /// wrapping (`next_pane`, `previous_pane`). Returns the focused pane.
    pub fn focus_cycle(&mut self, forward: bool) -> PaneId {
        let panes = self.panes();
        let i = panes.iter().position(|p| *p == self.focused).unwrap_or(0);
        let n = panes.len();
        let next = if forward {
            panes[(i + 1) % n]
        } else {
            panes[(i + n - 1) % n]
        };
        if next != self.focused {
            self.zoomed = None;
        }
        self.set_focus(next);
        next
    }

    /// Moves a divider of the focused pane by `cells` cells in `dir`
    /// (`resize_pane:DIR` passes 1; negative moves it the other way). The
    /// divider is the nearest one on the `dir` side of the focused pane
    /// (the pane grows); at that edge of the tab, the nearest one on the
    /// opposite side (the pane shrinks). Nothing changes when there is
    /// none or the minimum sizes stop it. Our reading of spec section 3.3:
    /// `resize_pane:DIR` always moves a divider towards `DIR`.
    pub fn resize(
        &mut self,
        dir: Direction,
        cells: i32,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), LayoutError> {
        let mut path = Vec::new();
        if !path_to(&self.root, self.focused, &mut path) {
            return Err(LayoutError::NoSuchPane(self.focused));
        }
        let axis = dir.axis();
        // The deepest ancestor along `axis` with the pane on the wanted
        // side: in `first` for a divider on the forward side.
        let find = |want_first: bool| {
            (0..path.len()).rev().find(|&depth| {
                let in_second = path[depth];
                matches!(node_at(&self.root, &path[..depth]),
                    Some(Node::Split { axis: a, .. }) if *a == axis)
                    && in_second != want_first
            })
        };
        let Some(depth) = find(dir.forward()).or_else(|| find(!dir.forward())) else {
            return Ok(());
        };
        let delta = if dir.forward() {
            i64::from(cells)
        } else {
            -i64::from(cells)
        };
        let node_path = path[..depth].to_vec();
        self.move_divider(&node_path, bounds, params, |cur, cell| {
            i64::from(cur) + delta * i64::from(cell)
        });
        Ok(())
    }

    /// Sets the split at `path` from `f(current first extent, cell)` (a
    /// pixel length, clamped to the minimum sizes).
    fn move_divider(
        &mut self,
        path: &[bool],
        bounds: Rect,
        params: &LayoutParams,
        f: impl FnOnce(u32, u32) -> i64,
    ) {
        let Some(rect) = rect_at(&self.root, path, bounds, params) else {
            return;
        };
        let Some(Node::Split {
            axis,
            ratio,
            first,
            second,
        }) = node_at_mut(&mut self.root, path)
        else {
            return;
        };
        let (_, len) = along(rect, *axis);
        let avail = len - params.divider.min(len);
        let cur = first_extent(avail, *axis, *ratio, first, second, params);
        let cell = cell_along(params, *axis);
        let want = f(cur, cell).clamp(0, i64::from(avail)) as u32;
        let new = clamp_first(want, avail, *axis, first, second, params);
        if avail > 0 {
            *ratio = ratio_for(new, avail);
        }
    }

    /// Sets the ratio of the split at `path` from a divider drag to pixel
    /// position `pos` along its axis (surface coordinates; the divider's
    /// leading edge follows `pos`, snapped to whole cells). An unknown path
    /// changes nothing.
    pub fn drag_divider(
        &mut self,
        path: &SplitPath,
        pos: u32,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), LayoutError> {
        let Some(rect) = rect_at(&self.root, &path.0, bounds, params) else {
            return Ok(());
        };
        let Some(axis) = self.axis_at(path) else {
            return Ok(());
        };
        let (start, _) = along(rect, axis);
        self.move_divider(&path.0, bounds, params, |_, cell| {
            let first = i64::from(pos) - i64::from(start);
            let cell = i64::from(cell.max(1));
            ((first + cell / 2).div_euclid(cell)) * cell
        });
        Ok(())
    }

    /// Every split back to an even share: each split's ratio follows the
    /// number of panes its children hold along its axis, so panes in a row
    /// or column get equal sizes.
    pub fn equalize(&mut self) {
        equalize_node(&mut self.root);
    }

    /// Zooms the focused pane, or ends the zoom.
    pub fn toggle_zoom(&mut self) {
        self.zoomed = match self.zoomed {
            Some(_) => None,
            None if matches!(self.root, Node::Leaf(_)) => None,
            None => Some(self.focused),
        };
    }

    /// Pane and divider rectangles inside `bounds`: the zoomed pane alone
    /// when zoomed, else every pane ([`layout_all`](Self::layout_all)).
    pub fn layout(&self, bounds: Rect, params: &LayoutParams) -> Layout {
        match self.zoomed {
            Some(z) => Layout {
                panes: vec![(z, bounds)],
                dividers: Vec::new(),
                cut: Vec::new(),
            },
            None => self.layout_all(bounds, params),
        }
    }

    /// The rectangle [`layout`](Self::layout) gives `pane` (`None` for a
    /// pane of another tree or one hidden by a zoom), without building the
    /// layout: nothing is allocated.
    pub fn pane_rect(&self, pane: PaneId, bounds: Rect, params: &LayoutParams) -> Option<Rect> {
        match self.zoomed {
            Some(z) => (z == pane).then_some(bounds),
            None => rect_in(&self.root, bounds, params, pane),
        }
    }

    /// Every pane and divider, ignoring the zoom.
    pub fn layout_all(&self, bounds: Rect, params: &LayoutParams) -> Layout {
        let mut out = Layout::default();
        layout_node(&self.root, bounds, params, &mut Vec::new(), &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reserving_ids_moves_the_counter_forward_only() {
        let before = super::PaneId::next().0;
        assert!(super::reserve_ids_above(before + 1000));
        let after = super::TabId::next().0;
        assert!(after > before + 1000);
        // Never backwards.
        assert!(super::reserve_ids_above(5));
        assert!(super::WindowId::next().0 > after);
        // Far ids are not chased.
        assert!(!super::reserve_ids_above(super::RESERVE_IDS_MAX));
        assert!(!super::reserve_ids_above(u64::MAX));
        assert!(super::PaneId::next().0 < super::RESERVE_IDS_MAX);
    }

    use super::*;

    const PARAMS: LayoutParams = LayoutParams {
        divider: 1,
        cell: (10, 20),
        min_cells: MIN_CELLS,
    };

    fn ids() -> (PaneId, PaneId, PaneId, PaneId) {
        (PaneId(1), PaneId(2), PaneId(3), PaneId(4))
    }

    #[test]
    fn single_pane_fills_the_tab() {
        let t = SplitTree::single(PaneId(1));
        let l = t.layout([0, 30, 800, 570], &PARAMS);
        assert_eq!(l.panes, [(PaneId(1), [0, 30, 800, 570])]);
        assert!(l.dividers.is_empty());
        assert_eq!(t.panes(), [PaneId(1)]);
        let mut t = t;
        t.toggle_zoom();
        assert_eq!(t.zoomed(), None, "a lone pane does not zoom");
        assert_eq!(t.clone().remove(PaneId(1)), Err(LayoutError::LastPane));
    }

    #[test]
    fn from_parts_checks_every_invariant() {
        let (a, b, c, _) = ids();
        let root = Node::Split {
            axis: Axis::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Leaf(a)),
            second: Box::new(Node::Leaf(b)),
        };
        let t = SplitTree::from_parts(root.clone(), b, Some(b), vec![b, a]).unwrap();
        assert_eq!(
            (t.focused(), t.zoomed(), t.history()),
            (b, Some(b), &[b, a][..])
        );
        assert_eq!(t.depth(), 2);
        assert_eq!(SplitTree::single(a).depth(), 1);
        let bad = [
            (root.clone(), c, None, vec![]),
            (root.clone(), a, Some(c), vec![]),
            (root.clone(), a, None, vec![c]),
            (root.clone(), a, None, vec![a, b, a]),
            (
                Node::Split {
                    axis: Axis::Vertical,
                    ratio: 1.0,
                    first: Box::new(Node::Leaf(a)),
                    second: Box::new(Node::Leaf(b)),
                },
                a,
                None,
                vec![],
            ),
            (
                Node::Split {
                    axis: Axis::Vertical,
                    ratio: 0.5,
                    first: Box::new(Node::Leaf(a)),
                    second: Box::new(Node::Leaf(a)),
                },
                a,
                None,
                vec![],
            ),
        ];
        for (root, focused, zoomed, history) in bad {
            assert!(SplitTree::from_parts(root, focused, zoomed, history).is_err());
        }
    }

    /// Parking and restoring swap a leaf: geometry, focus history, focus
    /// and zoom follow the slot (background-tasks spec 3, 5).
    #[test]
    fn replace_keeps_the_geometry_focus_and_zoom_of_the_slot() {
        let (a, b, c, d) = ids();
        let bounds = [0, 0, 805, 400];
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, b, bounds, &PARAMS).unwrap();
        t.split(b, Axis::Vertical, c, bounds, &PARAMS).unwrap();
        t.resize(Direction::Left, 3, bounds, &PARAMS).unwrap();
        let before = t.layout(bounds, &PARAMS);
        // Replace the focused pane `c` with `d`.
        t.replace(c, d).unwrap();
        t.check().unwrap();
        let after = t.layout(bounds, &PARAMS);
        let swap = |p: PaneId| if p == c { d } else { p };
        assert_eq!(
            after.panes,
            before
                .panes
                .iter()
                .map(|(p, r)| (swap(*p), *r))
                .collect::<Vec<_>>()
        );
        assert_eq!(after.dividers, before.dividers);
        assert_eq!(t.focused(), d);
        assert!(!t.contains(c));
        // Focus moves never reach the removed pane.
        for _ in 0..5 {
            assert_ne!(t.focus_cycle(true), c);
        }
        // Zoom follows the slot.
        t.focus(d).unwrap();
        t.toggle_zoom();
        t.replace(d, c).unwrap();
        assert_eq!(t.zoomed(), Some(c));
        assert_eq!(t.layout(bounds, &PARAMS).panes, [(c, bounds)]);
        // Errors: unknown old pane, new pane already present.
        assert_eq!(t.replace(d, a), Err(LayoutError::NoSuchPane(a)));
        assert_eq!(
            t.replace(PaneId(99), d),
            Err(LayoutError::NoSuchPane(PaneId(99)))
        );
        t.check().unwrap();
    }

    #[test]
    fn split_snaps_to_cells_and_gives_the_remainder_to_the_second() {
        let (a, b, ..) = ids();
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, b, [0, 0, 805, 400], &PARAMS)
            .unwrap();
        assert_eq!(t.focused(), b);
        let l = t.layout([0, 0, 805, 400], &PARAMS);
        // 804 available; half is 402, snapped to 40 cells = 400.
        assert_eq!(l.panes, [(a, [0, 0, 400, 400]), (b, [401, 0, 404, 400])]);
        assert_eq!(l.dividers, [(SplitPath(vec![]), [400, 0, 1, 400])]);
        // Growing the window by a few pixels moves nothing but the second.
        let l = t.layout([0, 0, 809, 400], &PARAMS);
        assert_eq!(l.panes[0].1, [0, 0, 400, 400]);
        assert_eq!(l.panes[1].1, [401, 0, 408, 400]);
    }

    #[test]
    fn too_small_splits_are_refused() {
        let (a, b, ..) = ids();
        let mut t = SplitTree::single(a);
        // 2 + 2 columns of 10 px plus a 1 px divider need 41 px.
        assert_eq!(
            t.split(a, Axis::Horizontal, b, [0, 0, 40, 100], &PARAMS),
            Err(LayoutError::TooSmall)
        );
        assert_eq!(t.panes(), [a]);
        t.split(a, Axis::Horizontal, b, [0, 0, 41, 100], &PARAMS)
            .unwrap();
        assert_eq!(
            t.split(b, Axis::Vertical, PaneId(9), [0, 0, 41, 40], &PARAMS),
            Err(LayoutError::TooSmall)
        );
        assert_eq!(
            t.split(
                PaneId(7),
                Axis::Vertical,
                PaneId(9),
                [0, 0, 100, 100],
                &PARAMS
            ),
            Err(LayoutError::NoSuchPane(PaneId(7)))
        );
        assert_eq!(
            t.split(a, Axis::Vertical, b, [0, 0, 100, 100], &PARAMS),
            Err(LayoutError::NoSuchPane(b)),
            "the new pane must be new"
        );
    }

    #[test]
    fn remove_restores_sibling_and_mru_focus() {
        let (a, b, c, d) = ids();
        let bounds = [0, 0, 800, 600];
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, b, bounds, &PARAMS).unwrap();
        t.split(b, Axis::Vertical, c, bounds, &PARAMS).unwrap();
        t.split(a, Axis::Vertical, d, bounds, &PARAMS).unwrap();
        // Focus history: d, c, b, a.
        t.focus(b).unwrap();
        t.remove(b).unwrap();
        assert_eq!(t.focused(), d, "most recently focused remaining");
        assert_eq!(t.panes(), [a, d, c]);
        t.remove(c).unwrap();
        assert_eq!(t.root(), &{
            Node::Split {
                axis: Axis::Vertical,
                ratio: 0.5,
                first: Box::new(Node::Leaf(a)),
                second: Box::new(Node::Leaf(d)),
            }
        });
        t.remove(d).unwrap();
        assert_eq!(t.focused(), a);
        assert_eq!(t.remove(a), Err(LayoutError::LastPane));
        assert_eq!(t.remove(d), Err(LayoutError::NoSuchPane(d)));
        t.check().unwrap();
    }

    /// a | b over c, with d right of everything:
    ///
    /// ```text
    /// +---+---+---+
    /// | a | b |   |
    /// |   +---+ d |
    /// |   | c |   |
    /// +---+---+---+
    /// ```
    fn grid() -> SplitTree {
        let (a, b, c, d) = ids();
        let bounds = [0, 0, 900, 601];
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, d, bounds, &PARAMS).unwrap();
        t.focus(a).unwrap();
        t.split(a, Axis::Horizontal, b, bounds, &PARAMS).unwrap();
        t.split(b, Axis::Vertical, c, bounds, &PARAMS).unwrap();
        t
    }

    #[test]
    fn directional_focus_follows_overlap_then_history() {
        let (a, b, c, d) = ids();
        let mut t = grid();
        let l = t.layout_all([0, 0, 900, 601], &PARAMS);
        assert_eq!(t.focused(), c);
        assert_eq!(t.focus_direction(Direction::Up, &l), Some(b));
        assert_eq!(t.focus_direction(Direction::Up, &l), None, "no wrap");
        assert_eq!(t.focus_direction(Direction::Left, &l), Some(a));
        // From a, right: b and c overlap a equally (300 rows of pixels
        // each); b was focused more recently than c.
        assert_eq!(t.focus_direction(Direction::Right, &l), Some(b));
        t.focus(c).unwrap();
        t.focus(a).unwrap();
        assert_eq!(t.focus_direction(Direction::Right, &l), Some(c));
        assert_eq!(t.focus_direction(Direction::Right, &l), Some(d));
        assert_eq!(t.focus_direction(Direction::Down, &l), None);
        t.check().unwrap();
    }

    /// If `neighbour` did not follow the rules of directional focus, or
    /// moved the focus, a swap would pick another pane than the arrow key
    /// reaches, or the person's focus would jump.
    #[test]
    fn neighbour_finds_what_focus_direction_finds_without_moving_focus() {
        let (a, b, c, d) = ids();
        let t = grid();
        let l = t.layout_all([0, 0, 900, 601], &PARAMS);
        assert_eq!(t.focused(), c);
        // b and c overlap a equally; c was focused more recently.
        assert_eq!(t.neighbour(a, Direction::Right, &l), Some(c));
        assert_eq!(t.neighbour(c, Direction::Up, &l), Some(b));
        assert_eq!(t.neighbour(b, Direction::Right, &l), Some(d));
        assert_eq!(t.neighbour(d, Direction::Right, &l), None, "no wrap");
        assert_eq!(t.neighbour(PaneId(99), Direction::Left, &l), None);
        assert_eq!(t.focused(), c, "nothing moved");
        for dir in [
            Direction::Left,
            Direction::Right,
            Direction::Up,
            Direction::Down,
        ] {
            let mut moved = t.clone();
            assert_eq!(
                moved.focus_direction(dir, &l),
                t.neighbour(t.focused(), dir, &l)
            );
        }
    }

    /// If a swap changed the shape, a ratio, the focus or the history,
    /// panes other than the two would change size, or the person's focus
    /// would stay in the old place instead of moving with the pane.
    #[test]
    fn swap_exchanges_two_slots_and_keeps_ratios_focus_and_history() {
        let (a, b, c, d) = ids();
        let bounds = [0, 0, 900, 601];
        let mut t = grid();
        t.focus(b).unwrap();
        t.resize(Direction::Right, 4, bounds, &PARAMS).unwrap();
        let before = t.layout_all(bounds, &PARAMS);
        let history = t.history().to_vec();
        t.swap(b, d).unwrap();
        t.check().unwrap();
        let after = t.layout_all(bounds, &PARAMS);
        assert_eq!(after.rect_of(b), before.rect_of(d));
        assert_eq!(after.rect_of(d), before.rect_of(b));
        assert_eq!(after.rect_of(a), before.rect_of(a));
        assert_eq!(after.rect_of(c), before.rect_of(c));
        assert_eq!(after.dividers, before.dividers);
        assert_eq!(t.focused(), b, "the focus moves with the pane");
        assert_eq!(t.history(), &history[..]);
        // Nested: a and c (different depths) swap back and forth.
        t.swap(a, c).unwrap();
        t.swap(c, a).unwrap();
        t.swap(b, d).unwrap();
        assert_eq!(t.layout_all(bounds, &PARAMS), before);
        // A zoom ends.
        t.toggle_zoom();
        assert_eq!(t.zoomed(), Some(b));
        t.swap(a, b).unwrap();
        assert_eq!(t.zoomed(), None);
        // Unknown panes change nothing; a pane with itself is a no-op.
        let same = t.clone();
        assert_eq!(
            t.swap(a, PaneId(99)),
            Err(LayoutError::NoSuchPane(PaneId(99)))
        );
        assert_eq!(
            t.swap(PaneId(98), a),
            Err(LayoutError::NoSuchPane(PaneId(98)))
        );
        t.swap(a, a).unwrap();
        assert_eq!(t, same);
        t.check().unwrap();
    }

    #[test]
    fn cycle_wraps_in_tree_order() {
        let (a, b, c, d) = ids();
        let mut t = grid();
        assert_eq!(t.panes(), [a, b, c, d]);
        assert_eq!(t.focus_cycle(true), d);
        assert_eq!(t.focus_cycle(true), a);
        assert_eq!(t.focus_cycle(false), d);
    }

    #[test]
    fn resize_moves_the_divider_towards_the_direction() {
        let (a, b, ..) = ids();
        let bounds = [0, 0, 801, 400];
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, b, bounds, &PARAMS).unwrap();
        t.focus(a).unwrap();
        let x = |t: &SplitTree| t.layout(bounds, &PARAMS).dividers[0].1[0];
        assert_eq!(x(&t), 400);
        t.resize(Direction::Right, 1, bounds, &PARAMS).unwrap();
        assert_eq!(x(&t), 410, "a grows by one cell");
        t.resize(Direction::Left, 3, bounds, &PARAMS).unwrap();
        assert_eq!(x(&t), 380);
        t.focus(b).unwrap();
        t.resize(Direction::Left, 1, bounds, &PARAMS).unwrap();
        assert_eq!(x(&t), 370, "b grows to the left");
        t.resize(Direction::Right, 100, bounds, &PARAMS).unwrap();
        assert_eq!(x(&t), 780, "b keeps two columns");
        // No vertical split: nothing to move.
        t.resize(Direction::Up, 1, bounds, &PARAMS).unwrap();
        assert_eq!(x(&t), 780);
        t.check().unwrap();
    }

    #[test]
    fn drag_and_equalize() {
        let (a, b, c, _) = ids();
        let bounds = [0, 0, 902, 400];
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, b, bounds, &PARAMS).unwrap();
        t.split(b, Axis::Horizontal, c, bounds, &PARAMS).unwrap();
        let l = t.layout(bounds, &PARAMS);
        let root = l.dividers[0].0.clone();
        assert_eq!(root, SplitPath(vec![]));
        assert_eq!(l.dividers[1].0, SplitPath(vec![true]));
        assert_eq!(t.axis_at(&root), Some(Axis::Horizontal));
        t.drag_divider(&root, 104, bounds, &PARAMS).unwrap();
        assert_eq!(t.layout(bounds, &PARAMS).panes[0].1, [0, 0, 100, 400]);
        t.drag_divider(&root, 0, bounds, &PARAMS).unwrap();
        assert_eq!(t.layout(bounds, &PARAMS).panes[0].1[2], 20, "minimum");
        t.equalize();
        let widths: Vec<u32> = t
            .layout(bounds, &PARAMS)
            .panes
            .iter()
            .map(|(_, r)| r[2])
            .collect();
        assert_eq!(widths, [300, 300, 300]);
    }

    #[test]
    fn zoom_lays_out_one_pane_and_ends_on_changes() {
        let (a, b, c, _) = ids();
        let bounds = [0, 0, 800, 600];
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, b, bounds, &PARAMS).unwrap();
        t.toggle_zoom();
        assert_eq!(t.zoomed(), Some(b));
        assert_eq!(t.layout(bounds, &PARAMS).panes, [(b, bounds)]);
        assert!(t.layout(bounds, &PARAMS).dividers.is_empty());
        assert_eq!(t.layout_all(bounds, &PARAMS).panes.len(), 2);
        t.focus(a).unwrap();
        assert_eq!(t.zoomed(), None, "moving focus ends the zoom");
        t.toggle_zoom();
        t.split(a, Axis::Vertical, c, bounds, &PARAMS).unwrap();
        assert_eq!(t.zoomed(), None, "splitting ends the zoom");
        t.toggle_zoom();
        t.remove(b).unwrap();
        assert_eq!(t.zoomed(), None, "closing ends the zoom");
    }

    #[test]
    fn hit_tests_on_the_layout() {
        let (a, b, ..) = ids();
        let bounds = [0, 0, 801, 400];
        let mut t = SplitTree::single(a);
        t.split(a, Axis::Horizontal, b, bounds, &PARAMS).unwrap();
        let l = t.layout(bounds, &PARAMS);
        assert_eq!(l.pane_at(10.0, 10.0), Some(a));
        assert_eq!(l.pane_at(401.0, 10.0), Some(b));
        assert_eq!(l.pane_at(400.5, 10.0), None, "on the divider");
        assert!(l.divider_at(398.0, 50.0, 3.0).is_some());
        assert!(l.divider_at(396.0, 50.0, 3.0).is_none());
    }

    #[test]
    fn ids_are_unique() {
        let a = PaneId::next();
        let b = TabId::next();
        let c = WindowId::next();
        assert!(a.0 < b.0 && b.0 < c.0);
    }

    // ------------------------------------------------- property tests

    /// xorshift64*: a deterministic generator so failures reproduce from
    /// the printed seed (no property-testing crate in the tree).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    fn area(r: Rect) -> u64 {
        u64::from(r[2]) * u64::from(r[3])
    }

    fn overlaps(a: Rect, b: Rect) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }

    fn inside(r: Rect, b: Rect) -> bool {
        r[0] >= b[0] && r[1] >= b[1] && r[0] + r[2] <= b[0] + b[2] && r[1] + r[3] <= b[1] + b[3]
    }

    /// Checks every layout invariant of spec section 21 for `t` in
    /// `bounds`, which fit the tree's minimum.
    fn check_layout(t: &SplitTree, bounds: Rect, params: &LayoutParams, live: &[PaneId]) {
        t.check().unwrap();
        let mut panes = t.panes();
        panes.sort();
        let mut expect = live.to_vec();
        expect.sort();
        assert_eq!(panes, expect, "leaves are exactly the live panes");
        let l = t.layout_all(bounds, params);
        assert_eq!(l.panes.len(), live.len());
        assert_eq!(l.dividers.len(), live.len() - 1);
        let rects: Vec<Rect> = l
            .panes
            .iter()
            .map(|(_, r)| *r)
            .chain(l.dividers.iter().map(|(_, r)| *r))
            .collect();
        let total: u64 = rects.iter().map(|r| area(*r)).sum();
        assert_eq!(total, area(bounds), "panes and dividers tile the tab");
        for (i, a) in rects.iter().enumerate() {
            assert!(inside(*a, bounds), "{a:?} outside {bounds:?}");
            for b in &rects[i + 1..] {
                assert!(!overlaps(*a, *b), "{a:?} overlaps {b:?}");
            }
        }
        for (p, r) in &l.panes {
            assert!(
                r[2] >= params.min_cells.0 * params.cell.0
                    && r[3] >= params.min_cells.1 * params.cell.1,
                "pane {p:?} below the minimum: {r:?}"
            );
        }
        for (p, r) in &l.dividers {
            let thick = match t.axis_at(p).unwrap() {
                Axis::Horizontal => r[2],
                Axis::Vertical => r[3],
            };
            assert_eq!(thick, params.divider);
        }
    }

    #[test]
    fn random_operation_sequences_keep_the_invariants() {
        for seed in 1..=300u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let params = LayoutParams {
                divider: 1 + rng.below(4) as u32,
                cell: (7 + rng.below(6) as u32, 14 + rng.below(8) as u32),
                min_cells: MIN_CELLS,
            };
            let bounds = [
                rng.below(50) as u32,
                rng.below(50) as u32,
                300 + rng.below(1300) as u32,
                150 + rng.below(800) as u32,
            ];
            let mut next = 1u64;
            let first = PaneId(next);
            let mut live = vec![first];
            let mut t = SplitTree::single(first);
            for step in 0..200 {
                let pick =
                    |rng: &mut Rng, live: &[PaneId]| live[rng.below(live.len() as u64) as usize];
                let dir = [
                    Direction::Left,
                    Direction::Right,
                    Direction::Up,
                    Direction::Down,
                ][rng.below(4) as usize];
                match rng.below(9) {
                    0 | 1 => {
                        next += 1;
                        let at = pick(&mut rng, &live);
                        let axis = if rng.below(2) == 0 {
                            Axis::Horizontal
                        } else {
                            Axis::Vertical
                        };
                        match t.split(at, axis, PaneId(next), bounds, &params) {
                            Ok(()) => {
                                live.push(PaneId(next));
                                assert_eq!(t.focused(), PaneId(next));
                            }
                            Err(LayoutError::TooSmall) => {}
                            Err(e) => panic!("seed {seed} step {step}: {e}"),
                        }
                    }
                    2 => {
                        let p = pick(&mut rng, &live);
                        match t.remove(p) {
                            Ok(()) => live.retain(|x| *x != p),
                            Err(LayoutError::LastPane) => assert_eq!(live.len(), 1),
                            Err(e) => panic!("seed {seed} step {step}: {e}"),
                        }
                    }
                    3 => {
                        let p = pick(&mut rng, &live);
                        t.focus(p).unwrap();
                        assert_eq!(t.focused(), p);
                    }
                    4 => {
                        let l = t.layout_all(bounds, &params);
                        let before = t.focused();
                        if let Some(p) = t.focus_direction(dir, &l) {
                            assert_ne!(p, before);
                        } else {
                            assert_eq!(t.focused(), before);
                        }
                    }
                    5 => t
                        .resize(dir, rng.below(5) as i32 - 1, bounds, &params)
                        .unwrap(),
                    6 => {
                        let l = t.layout_all(bounds, &params);
                        if !l.dividers.is_empty() {
                            let path = l.dividers[rng.below(l.dividers.len() as u64) as usize]
                                .0
                                .clone();
                            let pos = rng.below(u64::from(bounds[0] + bounds[2] + 100)) as u32;
                            t.drag_divider(&path, pos, bounds, &params).unwrap();
                        }
                    }
                    7 => t.equalize(),
                    _ => {
                        t.toggle_zoom();
                        if let Some(z) = t.zoomed() {
                            assert_eq!(z, t.focused());
                            assert_eq!(t.layout(bounds, &params).panes, [(z, bounds)]);
                        }
                    }
                }
                check_layout(&t, bounds, &params, &live);
                // Smaller windows never panic and stay inside the bounds.
                let small = [
                    bounds[0],
                    bounds[1],
                    rng.below(200) as u32,
                    rng.below(100) as u32,
                ];
                for (_, r) in t.layout_all(small, &params).panes {
                    assert!(inside(r, small), "seed {seed}: {r:?} outside {small:?}");
                }
            }
        }
    }
}
