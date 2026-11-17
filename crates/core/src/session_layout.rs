//! The layout model of a window, shared by local windows, the session
//! daemon and session clients (`docs/specs/remote-sessions.md` 5.1, 5.3,
//! 5.4, 5.5, 5.6, 5.7; WP-LAYOUT).
//!
//! [`SessionLayout`] holds what daily-driver spec 3 and background-tasks
//! spec 3 to 7 decide: the tabs and their split trees (zoom, focus and
//! focus history included), the active tab, the tray of parked panes, the
//! tab markers, the per-pane facts the rules need (profile, monitors, the
//! shell jobs table), and the pure parts of parking, restoring, closing
//! and splitting. `TerminalWindow` uses it for local windows (WP-GUIA); the
//! daemon applies intents to it and broadcasts its document; a client
//! rebuilds it from each received document.
//!
//! Geometry is in session cells (spec 5.3): [`CELL_PARAMS`] (one-cell
//! dividers, cells of 1 × 1, [`MIN_CELLS`]) over `[0, 0, cols, rows]`.
//!
//! # The tree
//!
//! A tab's tree is a [`TabTree`]: the same rules as
//! [`crate::layout::SplitTree`] (the local window's tree, ADR 0126), with a
//! constructor from parts and a focus-history accessor, which a layout
//! document needs and `SplitTree` does not offer (its fields are private
//! and `layout.rs` is outside this package). The tests of this module run
//! random operation sequences on both and require identical trees, focus,
//! zoom and rectangles after every step, so the two cannot drift apart
//! unnoticed.
//!
//! # Equality
//!
//! Two layouts are equal when everything their layout documents carry is
//! equal: tabs (ids, names, trees with ratios, focus, history and zoom,
//! markers), the active tab, the tray cards and the per-pane records.
//! Daemon-side working state that never crosses the wire is not compared:
//! the shell jobs tables (they travel as `PaneMeta`), the Ctrl+Z undo slot,
//! when each tab was hidden (activity grace) and the [`LayoutRules`].
//! So `SessionLayout::from_doc(&x.to_doc(..), ..) == x` holds.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hermitty_session_proto::ProtoError;
use hermitty_session_proto::ids as wire;
use hermitty_session_proto::intent::{
    self as pi, Intent, IntentOutcome, Launch, ParkReason, RestoreHow, SizePolicy, TaskSelector,
};
use hermitty_session_proto::layout::{
    self as pl, LayoutDoc, PaneFacts, Progress, TabDoc, TaskStateDoc, TrayDoc,
};
use hermitty_session_proto::text;

use crate::jobs::PaneJobs;
use crate::layout::{
    Axis, Direction, Layout, LayoutError as TreeError, LayoutParams, MIN_CELLS, Node, PaneId, Rect,
    SplitPath, TabId,
};
use crate::park::{MAX_PARKED, TaskState, TrayError};

/// A rectangle in session cells (spec 5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellRect {
    /// Left column.
    pub x: u16,
    /// Top row.
    pub y: u16,
    /// Width in columns.
    pub cols: u16,
    /// Height in rows.
    pub rows: u16,
}

impl CellRect {
    fn from_rect(r: Rect) -> Self {
        let c = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
        Self {
            x: c(r[0]),
            y: c(r[1]),
            cols: c(r[2]),
            rows: c(r[3]),
        }
    }
}

/// What to start for a new pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnSpec {
    /// Profile, directory and argv asked for.
    pub launch: Launch,
    /// Inherit the working directory of this pane when `launch.cwd` is
    /// `None`.
    pub inherit_cwd_from: Option<PaneId>,
    /// Grid size in cells (columns, rows).
    pub size: (u16, u16),
}

/// Where a spawned pane goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// A new tab at this position.
    NewTab {
        /// 0-based position.
        index: usize,
    },
    /// A split of a pane.
    Split {
        /// The pane split.
        of: PaneId,
        /// Axis.
        axis: Axis,
    },
    /// In place of a pane (restore, respawn after park).
    Replace {
        /// The pane replaced.
        of: PaneId,
    },
}

/// A side effect the owner of the layout carries out after
/// [`SessionLayout::apply`] (spawning and ending processes, resizing
/// PTYs, typing job commands). The layout itself is already updated.
///
/// Order: spawns, ends, typed bytes and respawns first (in the order the
/// rule produced them), then one `Resize` per pane whose grid size changed
/// (tab order, tree order), then `FocusChanged` when the session's focused
/// pane changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Start a pane.
    Spawn {
        /// Its id (already in the layout).
        pane: PaneId,
        /// What to run.
        spec: SpawnSpec,
        /// Where it went.
        place: Place,
    },
    /// End a pane's process and drop the pane.
    End {
        /// Pane.
        pane: PaneId,
    },
    /// The pane's grid size changed.
    Resize {
        /// Pane.
        pane: PaneId,
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// The focused pane changed (focus reports, spec 5.5).
    FocusChanged {
        /// Previously focused.
        from: Option<PaneId>,
        /// Now focused.
        to: PaneId,
    },
    /// Type these bytes into the pane (`fg %N\r`, background-tasks 7).
    TypeJob {
        /// Pane.
        pane: PaneId,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// Respawn the pane's program in place.
    Respawn {
        /// Pane.
        pane: PaneId,
    },
}

/// What [`SessionLayout::apply`] needs to know about the panes.
pub struct IntentCtx<'a> {
    /// Session size in cells.
    pub cols: u16,
    /// Session size in cells.
    pub rows: u16,
    /// Wall clock in milliseconds since the Unix epoch (tray times).
    pub now_ms: u64,
    /// `program_running` of a pane (daily-driver 3.5).
    pub program_running: &'a dyn Fn(PaneId) -> Option<bool>,
    /// What the jobs rule needs to know before typing (background-tasks 7).
    /// Its `exited` flag also decides parking (an ended pane is not parked)
    /// and respawning (only an ended pane is respawned).
    pub jobs: &'a dyn Fn(PaneId) -> Option<crate::jobs::TypingFacts>,
}

impl IntentCtx<'_> {
    fn bounds(&self) -> Rect {
        [
            0,
            0,
            u32::from(self.cols.max(1)),
            u32::from(self.rows.max(1)),
        ]
    }

    fn exited(&self, p: PaneId) -> bool {
        (self.jobs)(p).is_some_and(|f| f.exited)
    }
}

/// Why an intent was not applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntentError {
    /// An id no longer exists.
    Stale,
    /// A running program needs confirmation (this text).
    NeedsConfirm(String),
    /// Refused (a limit, a rule; this text is shown).
    Refused(String),
}

impl IntentError {
    /// The answer a client gets (spec 5.6): `Stale`, `NeedsConfirm`, or
    /// `Failed` with the reason, clipped to 4 KiB.
    #[must_use]
    pub fn outcome(&self) -> IntentOutcome {
        match self {
            Self::Stale => IntentOutcome::Stale,
            Self::NeedsConfirm(t) => {
                IntentOutcome::NeedsConfirm(text::sanitize(t, text::MESSAGE_MAX))
            }
            Self::Refused(t) => IntentOutcome::Failed(text::sanitize(t, text::MESSAGE_MAX)),
        }
    }
}

/// The answer to an intent: `Applied { rev }` (the revision of the document
/// the owner broadcasts next) or the error's [`IntentError::outcome`].
#[must_use]
pub fn outcome_of(r: &Result<Vec<Effect>, IntentError>, rev: u64) -> IntentOutcome {
    match r {
        Ok(_) => IntentOutcome::Applied { rev },
        Err(e) => e.outcome(),
    }
}

fn refused(s: impl Into<String>) -> IntentError {
    IntentError::Refused(s.into())
}

/// Why a layout document could not become a [`SessionLayout`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// The document failed validation.
    Invalid(hermitty_session_proto::ProtoError),
    /// Not implemented by this build (WP-0 skeleton; no longer returned).
    Unimplemented,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(e) => e.fmt(f),
            Self::Unimplemented => f.write_str("session layouts are not implemented yet"),
        }
    }
}

impl std::error::Error for LayoutError {}

/// Maps wire ids (spec 3.4) to this process's `core::layout` ids and back.
/// A client allocates fresh ids for wire ids it has not seen; the daemon
/// uses [`IdentityIds`].
pub trait WireIds {
    /// This process's id for a wire pane id (allocated on first sight).
    fn pane(&mut self, w: u64) -> PaneId;
    /// This process's id for a wire tab id (allocated on first sight).
    fn tab(&mut self, w: u64) -> TabId;
    /// The wire id of a pane of this process.
    fn wire_pane(&self, p: PaneId) -> u64;
    /// The wire id of a tab of this process.
    fn wire_tab(&self, t: TabId) -> u64;
}

/// The daemon's mapping: a wire id is the core id (spec 3.4). Complete.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdentityIds;

impl WireIds for IdentityIds {
    fn pane(&mut self, w: u64) -> PaneId {
        PaneId(w)
    }
    fn tab(&mut self, w: u64) -> TabId {
        TabId(w)
    }
    fn wire_pane(&self, p: PaneId) -> u64 {
        p.0
    }
    fn wire_tab(&self, t: TabId) -> u64 {
        t.0
    }
}

// ------------------------------------------------------------ cell geometry

/// Layout parameters of a session (spec 5.3): one-cell dividers, cells of
/// one unit, panes of at least [`MIN_CELLS`].
pub const CELL_PARAMS: LayoutParams = LayoutParams {
    divider: 1,
    cell: (1, 1),
    min_cells: MIN_CELLS,
};

/// A tab's activity marker is not set within this time of the tab being
/// hidden (as the local window's `ACTIVITY_GRACE`, 2 s).
pub const ACTIVITY_GRACE_MS: u64 = 2_000;

/// Running parked tasks named in a close confirmation (as the local
/// window).
const NAMED_IN_CONFIRM: usize = 3;

fn forward(d: Direction) -> bool {
    matches!(d, Direction::Right | Direction::Down)
}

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

/// The smallest extent of `node` along `axis`.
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

/// The first child's extent: the ratio snapped to whole cells, then
/// clamped so both children keep their minimum when there is room.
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

fn depth_of(n: &Node) -> usize {
    match n {
        Node::Leaf(_) => 1,
        Node::Split { first, second, .. } => 1 + depth_of(first).max(depth_of(second)),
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

/// Units along `axis` for an even share.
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

// ----------------------------------------------------------------- the tree

/// One tab's panes: a binary split tree, its focused pane, its zoomed pane
/// and its focus history (most recent first). The rules are those of
/// [`crate::layout::SplitTree`] (daily-driver spec 3.2, 3.3): splitting,
/// removing and moving focus end a zoom; removing focuses the most
/// recently focused remaining pane, else the sibling's first leaf;
/// directional focus picks the nearest edge, then the largest overlap,
/// then the most recently focused, then the top or left pane.
#[derive(Clone, Debug, PartialEq)]
pub struct TabTree {
    root: Node,
    focused: PaneId,
    zoomed: Option<PaneId>,
    history: Vec<PaneId>,
}

impl TabTree {
    /// A tab with one pane.
    #[must_use]
    pub fn single(pane: PaneId) -> Self {
        Self {
            root: Node::Leaf(pane),
            focused: pane,
            zoomed: None,
            history: vec![pane],
        }
    }

    /// A tree from its parts (a received document), refused unless
    /// [`check`](Self::check) accepts it.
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
    #[must_use]
    pub fn root(&self) -> &Node {
        &self.root
    }

    /// The focused pane.
    #[must_use]
    pub fn focused(&self) -> PaneId {
        self.focused
    }

    /// The zoomed pane.
    #[must_use]
    pub fn zoomed(&self) -> Option<PaneId> {
        self.zoomed
    }

    /// Focus history, most recent first.
    #[must_use]
    pub fn history(&self) -> &[PaneId] {
        &self.history
    }

    /// Every pane, in tree order (left/top first).
    #[must_use]
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        leaves(&self.root, &mut out);
        out
    }

    /// Whether `pane` is a leaf of this tree.
    #[must_use]
    pub fn contains(&self, pane: PaneId) -> bool {
        path_to(&self.root, pane, &mut Vec::new())
    }

    /// Number of panes.
    #[must_use]
    pub fn pane_count(&self) -> usize {
        self.panes().len()
    }

    /// Whether the tree holds exactly one pane.
    #[must_use]
    pub fn is_single(&self) -> bool {
        matches!(self.root, Node::Leaf(_))
    }

    /// Levels of the tree (a lone leaf is 1), as `LayoutDoc::validate`
    /// counts them.
    #[must_use]
    pub fn depth(&self) -> usize {
        depth_of(&self.root)
    }

    /// The split axis of the inner node at `path`, if it is one.
    #[must_use]
    pub fn axis_at(&self, path: &SplitPath) -> Option<Axis> {
        match node_at(&self.root, &path.0)? {
            Node::Split { axis, .. } => Some(*axis),
            Node::Leaf(_) => None,
        }
    }

    /// Checks the invariants: no pane twice, focus and zoom on leaves,
    /// history of distinct leaves, every ratio in `(0, 1)`.
    pub fn check(&self) -> Result<(), String> {
        let panes = self.panes();
        let set: BTreeSet<PaneId> = panes.iter().copied().collect();
        if set.len() != panes.len() {
            return Err(format!("duplicate pane in {panes:?}"));
        }
        if !set.contains(&self.focused) {
            return Err(format!("focused {:?} not in {panes:?}", self.focused));
        }
        if let Some(z) = self.zoomed
            && !set.contains(&z)
        {
            return Err(format!("zoomed {z:?} not in {panes:?}"));
        }
        let hist: BTreeSet<PaneId> = self.history.iter().copied().collect();
        if hist.len() != self.history.len() || !hist.is_subset(&set) {
            return Err(format!("bad history {:?}", self.history));
        }
        if !ratios_ok(&self.root) {
            return Err("ratio outside (0, 1)".into());
        }
        Ok(())
    }

    /// Splits `at` and puts `new` right of or below it; `new` becomes
    /// focused; zoom ends. Each half must keep the minimum size inside
    /// `bounds`.
    pub fn split(
        &mut self,
        at: PaneId,
        axis: Axis,
        new: PaneId,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), TreeError> {
        if self.contains(new) {
            return Err(TreeError::NoSuchPane(new));
        }
        let mut path = Vec::new();
        if !path_to(&self.root, at, &mut path) {
            return Err(TreeError::NoSuchPane(at));
        }
        let rect = rect_at(&self.root, &path, bounds, params).ok_or(TreeError::NoSuchPane(at))?;
        let (_, len) = along(rect, axis);
        let leaf_min = min_extent(&Node::Leaf(at), axis, params);
        if len < leaf_min.saturating_mul(2).saturating_add(params.divider) {
            return Err(TreeError::TooSmall);
        }
        let node = node_at_mut(&mut self.root, &path).ok_or(TreeError::NoSuchPane(at))?;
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
    /// the most recently focused remaining pane, else the sibling's first
    /// leaf. Zoom ends.
    pub fn remove(&mut self, pane: PaneId) -> Result<(), TreeError> {
        if self.root == Node::Leaf(pane) {
            return Err(TreeError::LastPane);
        }
        let mut path = Vec::new();
        if !path_to(&self.root, pane, &mut path) {
            return Err(TreeError::NoSuchPane(pane));
        }
        let leaf_side = path.pop().ok_or(TreeError::LastPane)?;
        let parent = node_at_mut(&mut self.root, &path).ok_or(TreeError::NoSuchPane(pane))?;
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

    /// Puts `new` in the leaf of `old` (parking and restoring): shape,
    /// ratios, focus, zoom and history slot stay.
    pub fn replace(&mut self, old: PaneId, new: PaneId) -> Result<(), TreeError> {
        if self.contains(new) {
            return Err(TreeError::NoSuchPane(new));
        }
        let mut path = Vec::new();
        if !path_to(&self.root, old, &mut path) {
            return Err(TreeError::NoSuchPane(old));
        }
        let leaf = node_at_mut(&mut self.root, &path).ok_or(TreeError::NoSuchPane(old))?;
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

    /// Moves focus to the nearest pane in `dir` (see the type's rules).
    /// `layout` must be the unzoomed layout; a move ends the zoom. `None`
    /// at an edge (no wrap).
    pub fn focus_direction(&mut self, dir: Direction, layout: &Layout) -> Option<PaneId> {
        let f = layout.rect_of(self.focused)?;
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
            .filter(|(p, _)| *p != self.focused)
            .filter_map(|(p, r)| {
                let (c0, c1) = span(*r, axis);
                let distance = if forward(dir) { c0 - f1 } else { f0 - c1 };
                if distance < 0 {
                    return None;
                }
                let (q0, q1) = span(*r, perp);
                let overlap = q1.min(p1) - q0.max(p0);
                (overlap > 0).then_some((distance, -overlap, rank(*p), q0, *p))
            })
            .min()?;
        let target = best.4;
        self.zoomed = None;
        self.set_focus(target);
        Some(target)
    }

    /// Focuses `pane`; focusing another pane ends a zoom.
    pub fn focus(&mut self, pane: PaneId) -> Result<(), TreeError> {
        if !self.contains(pane) {
            return Err(TreeError::NoSuchPane(pane));
        }
        if pane != self.focused {
            self.zoomed = None;
        }
        self.set_focus(pane);
        Ok(())
    }

    /// Focuses the next or previous pane in tree order, wrapping.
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

    /// Moves a divider of the focused pane by `cells` cells towards `dir`
    /// (`resize_pane:DIR`).
    pub fn resize(
        &mut self,
        dir: Direction,
        cells: i32,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), TreeError> {
        let mut path = Vec::new();
        if !path_to(&self.root, self.focused, &mut path) {
            return Err(TreeError::NoSuchPane(self.focused));
        }
        let axis = dir.axis();
        let find = |want_first: bool| {
            (0..path.len()).rev().find(|&depth| {
                let in_second = path[depth];
                matches!(node_at(&self.root, &path[..depth]),
                    Some(Node::Split { axis: a, .. }) if *a == axis)
                    && in_second != want_first
            })
        };
        let Some(depth) = find(forward(dir)).or_else(|| find(!forward(dir))) else {
            return Ok(());
        };
        let delta = if forward(dir) {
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

    /// Sets the split at `path` from a divider drag to position `pos`
    /// along its axis (the divider's leading edge, snapped to cells). An
    /// unknown path changes nothing.
    pub fn drag_divider(
        &mut self,
        path: &SplitPath,
        pos: u32,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), TreeError> {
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

    /// Every split back to an even share.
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

    /// Pane and divider rectangles: the zoomed pane alone when zoomed.
    #[must_use]
    pub fn layout(&self, bounds: Rect, params: &LayoutParams) -> Layout {
        match self.zoomed {
            Some(z) => Layout {
                panes: vec![(z, bounds)],
                dividers: Vec::new(),
            },
            None => self.layout_all(bounds, params),
        }
    }

    /// Every pane and divider, ignoring the zoom.
    #[must_use]
    pub fn layout_all(&self, bounds: Rect, params: &LayoutParams) -> Layout {
        let mut out = Layout::default();
        layout_node(&self.root, bounds, params, &mut Vec::new(), &mut out);
        out
    }
}

// ------------------------------------------------------------ the model

/// One tab of a [`SessionLayout`].
#[derive(Clone, Debug)]
pub struct LayoutTab {
    id: TabId,
    name: Option<String>,
    tree: TabTree,
    bell: bool,
    activity: bool,
    progress: Progress,
    /// When it was last hidden (daemon wall clock; activity grace). Not
    /// in the document.
    hidden_since_ms: Option<u64>,
}

impl PartialEq for LayoutTab {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id
            && self.name == o.name
            && self.tree == o.tree
            && self.bell == o.bell
            && self.activity == o.activity
            && self.progress == o.progress
    }
}

impl LayoutTab {
    fn new(id: TabId, tree: TabTree) -> Self {
        Self {
            id,
            name: None,
            tree,
            bell: false,
            activity: false,
            progress: Progress::None,
            hidden_since_ms: None,
        }
    }

    /// Id.
    #[must_use]
    pub fn id(&self) -> TabId {
        self.id
    }

    /// The user's name for it.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Its split tree.
    #[must_use]
    pub fn tree(&self) -> &TabTree {
        &self.tree
    }

    /// Bell marker.
    #[must_use]
    pub fn bell(&self) -> bool {
        self.bell
    }

    /// Activity marker.
    #[must_use]
    pub fn activity(&self) -> bool {
        self.activity
    }

    /// Progress of its focused pane (OSC 9;4).
    #[must_use]
    pub fn progress(&self) -> Progress {
        self.progress
    }
}

/// One parked task (spec 5.7). Times are the daemon's wall clock in
/// milliseconds; local windows convert with their own clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayCard {
    pane: PaneId,
    from_tab: TabId,
    parked_ms: u64,
    started_ms: u64,
    state: TaskStateDoc,
    bell: bool,
    activity: bool,
    unseen: bool,
    title: String,
}

impl TrayCard {
    /// The parked pane.
    #[must_use]
    pub fn pane(&self) -> PaneId {
        self.pane
    }
    /// The tab it was parked from (may no longer exist).
    #[must_use]
    pub fn from_tab(&self) -> TabId {
        self.from_tab
    }
    /// When it was parked.
    #[must_use]
    pub fn parked_ms(&self) -> u64 {
        self.parked_ms
    }
    /// When its running command started, else when it was parked.
    #[must_use]
    pub fn started_ms(&self) -> u64 {
        self.started_ms
    }
    /// State, in document form.
    #[must_use]
    pub fn state(&self) -> TaskStateDoc {
        self.state
    }
    /// State, in `park` form.
    #[must_use]
    pub fn task_state(&self) -> TaskState {
        task_state_from_doc(self.state)
    }
    /// Rang the bell while parked.
    #[must_use]
    pub fn bell(&self) -> bool {
        self.bell
    }
    /// Printed since the tray was last looked at.
    #[must_use]
    pub fn activity(&self) -> bool {
        self.activity
    }
    /// Finished or ended and not seen yet.
    #[must_use]
    pub fn unseen(&self) -> bool {
        self.unseen
    }
    /// Card title (sanitised).
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }
}

/// `park::TaskState` of a document state.
#[must_use]
pub fn task_state_from_doc(s: TaskStateDoc) -> TaskState {
    match s {
        TaskStateDoc::Running => TaskState::Running,
        TaskStateDoc::Done { exit } => TaskState::Done { exit },
        TaskStateDoc::Idle => TaskState::Idle,
        TaskStateDoc::Ended { code, signal } => TaskState::Ended { code, signal },
    }
}

/// The document form of a `park::TaskState`.
#[must_use]
pub fn task_state_to_doc(s: TaskState) -> TaskStateDoc {
    match s {
        TaskState::Running => TaskStateDoc::Running,
        TaskState::Done { exit } => TaskStateDoc::Done { exit },
        TaskState::Idle => TaskStateDoc::Idle,
        TaskState::Ended { code, signal } => TaskStateDoc::Ended { code, signal },
    }
}

/// How long a parked task has run, on a client (spec 5.7): the daemon's
/// `daemon_now_ms − started_ms` plus the time since the document arrived,
/// never the client's own wall clock (the hosts' clocks may differ).
#[must_use]
pub fn task_elapsed(started_ms: u64, daemon_now_ms: u64, since_received: Duration) -> Duration {
    Duration::from_millis(daemon_now_ms.saturating_sub(started_ms)).saturating_add(since_received)
}

/// What the layout keeps per pane (spec 5.1's `PaneMeta`, the parts the
/// layout rules use; engine facts come from the owner in `to_doc`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneRecord {
    /// Profile name (`None`: the default profile).
    pub profile: Option<String>,
    /// Activity monitoring on (`monitor_activity`, spec 12.2).
    pub monitor_activity: bool,
    /// Silence monitoring period in seconds; 0 off.
    pub monitor_silence_s: u32,
}

/// Settings of the layout rules that come from the owner's configuration.
/// Not part of the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutRules {
    /// `tabs.new_tab_position = "after_current"` (default: end).
    pub new_tab_after_current: bool,
    /// `parking.restore_replaces = "close_idle"` (default): restoring in
    /// place closes the replaced pane when it is an idle shell.
    pub restore_close_idle: bool,
    /// Most tabs (spec 4.5; at most `Limits::layout_tabs`).
    pub max_tabs: usize,
    /// Most panes, tabs and tray together (at most `Limits::layout_panes`).
    pub max_panes: usize,
    /// Deepest tree (at most `Limits::layout_depth`).
    pub max_depth: usize,
}

impl Default for LayoutRules {
    fn default() -> Self {
        let l = hermitty_session_proto::Limits::default();
        Self {
            new_tab_after_current: false,
            restore_close_idle: true,
            max_tabs: l.layout_tabs,
            max_panes: l.layout_panes,
            max_depth: l.layout_depth,
        }
    }
}

/// Where a pane is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loc {
    Tab(usize),
    Tray(usize),
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseWhat {
    Pane(PaneId),
    Tab(usize),
}

/// Tabs, active tab, tray, markers and per-pane records of one window or
/// session. Empty (no tabs) means ended: the last tab closed.
#[derive(Clone, Debug, Default)]
pub struct SessionLayout {
    tabs: Vec<LayoutTab>,
    active: usize,
    tray: Vec<TrayCard>,
    /// Every pane of the tabs and the tray, and no other.
    panes: BTreeMap<PaneId, PaneRecord>,
    /// Shell jobs tables (daemon only; travel as `PaneMeta`).
    jobs: BTreeMap<PaneId, PaneJobs>,
    /// The last Ctrl+Z park: (parked, replacement).
    undo: Option<(PaneId, PaneId)>,
    rules: LayoutRules,
}

impl PartialEq for SessionLayout {
    fn eq(&self, o: &Self) -> bool {
        self.tabs == o.tabs
            && self.active == o.active
            && self.tray == o.tray
            && self.panes == o.panes
    }
}

impl SessionLayout {
    // ------------------------------------------------------ construction

    /// A layout of one tab holding `pane`.
    #[must_use]
    pub fn new(pane: PaneId, tab: TabId) -> Self {
        let mut panes = BTreeMap::new();
        panes.insert(pane, PaneRecord::default());
        Self {
            tabs: vec![LayoutTab::new(tab, TabTree::single(pane))],
            active: 0,
            tray: Vec::new(),
            panes,
            jobs: BTreeMap::new(),
            undo: None,
            rules: LayoutRules::default(),
        }
    }

    /// A new session's layout (`new-session`): one tab whose pane runs
    /// `launch` at the whole session size, and the spawn to carry out.
    #[must_use]
    pub fn start(launch: Launch, cols: u16, rows: u16) -> (Self, Effect) {
        let pane = PaneId::next();
        let mut s = Self::new(pane, TabId::next());
        if let Some(r) = s.panes.get_mut(&pane) {
            r.profile.clone_from(&launch.profile);
        }
        let fx = Effect::Spawn {
            pane,
            spec: SpawnSpec {
                launch,
                inherit_cwd_from: None,
                size: (cols.max(1), rows.max(1)),
            },
            place: Place::NewTab { index: 0 },
        };
        (s, fx)
    }

    /// The rules in force.
    #[must_use]
    pub fn rules(&self) -> LayoutRules {
        self.rules
    }

    /// Sets the rules (from the owner's configuration). Limits are capped
    /// at the protocol's (`Limits::default()`), so documents stay valid.
    pub fn set_rules(&mut self, r: LayoutRules) {
        let d = LayoutRules::default();
        self.rules = LayoutRules {
            max_tabs: r.max_tabs.min(d.max_tabs).max(1),
            max_panes: r.max_panes.min(d.max_panes).max(1),
            max_depth: r.max_depth.min(d.max_depth).max(1),
            ..r
        };
    }

    // --------------------------------------------------------- accessors

    /// No tabs: the session has ended.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// The tabs, in order.
    #[must_use]
    pub fn tabs(&self) -> &[LayoutTab] {
        &self.tabs
    }

    /// A tab by id.
    #[must_use]
    pub fn tab(&self, id: TabId) -> Option<&LayoutTab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    /// The active tab.
    #[must_use]
    pub fn active_tab(&self) -> Option<TabId> {
        self.tabs.get(self.active).map(|t| t.id)
    }

    /// The active tab's position.
    #[must_use]
    pub fn active_index(&self) -> usize {
        self.active
    }

    /// The session's focused pane: the active tab's.
    #[must_use]
    pub fn focused_pane(&self) -> Option<PaneId> {
        self.tabs.get(self.active).map(|t| t.tree.focused)
    }

    /// The parked tasks, oldest first.
    #[must_use]
    pub fn tray(&self) -> &[TrayCard] {
        &self.tray
    }

    /// A parked task by pane.
    #[must_use]
    pub fn tray_card(&self, pane: PaneId) -> Option<&TrayCard> {
        self.tray.iter().find(|c| c.pane == pane)
    }

    /// Every pane: the tabs' in tab and tree order, then the tray's.
    #[must_use]
    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut out: Vec<PaneId> = self.tabs.iter().flat_map(|t| t.tree.panes()).collect();
        out.extend(self.tray.iter().map(|c| c.pane));
        out
    }

    /// Whether `pane` is in a tab or the tray.
    #[must_use]
    pub fn contains_pane(&self, pane: PaneId) -> bool {
        self.panes.contains_key(&pane)
    }

    /// The tab holding `pane` (`None` for parked and unknown panes).
    #[must_use]
    pub fn tab_of(&self, pane: PaneId) -> Option<TabId> {
        match self.locate(pane) {
            Loc::Tab(i) => Some(self.tabs[i].id),
            _ => None,
        }
    }

    /// The record of a pane.
    #[must_use]
    pub fn pane_record(&self, pane: PaneId) -> Option<&PaneRecord> {
        self.panes.get(&pane)
    }

    /// Sets the profile the owner resolved for a pane (a spawn with
    /// `profile: None` gets the default profile's name).
    pub fn set_profile(&mut self, pane: PaneId, profile: Option<String>) {
        if let Some(r) = self.panes.get_mut(&pane) {
            r.profile = profile.map(|p| text::sanitize(&p, text::NAME_MAX));
        }
    }

    /// A pane's shell jobs table (daemon side).
    #[must_use]
    pub fn jobs(&self, pane: PaneId) -> Option<&PaneJobs> {
        self.jobs.get(&pane)
    }

    /// A pane's shell jobs table, mutable (reports and prompt marks are
    /// fed here; created on first use for a known pane).
    pub fn jobs_mut(&mut self, pane: PaneId) -> Option<&mut PaneJobs> {
        if !self.panes.contains_key(&pane) {
            return None;
        }
        Some(self.jobs.entry(pane).or_default())
    }

    /// Sets a pane's jobs table (for example with its token at spawn).
    pub fn set_jobs(&mut self, pane: PaneId, jobs: PaneJobs) {
        if self.panes.contains_key(&pane) {
            self.jobs.insert(pane, jobs);
        }
    }

    fn locate(&self, pane: PaneId) -> Loc {
        if let Some(i) = self.tabs.iter().position(|t| t.tree.contains(pane)) {
            return Loc::Tab(i);
        }
        match self.tray.iter().position(|c| c.pane == pane) {
            Some(i) => Loc::Tray(i),
            None => Loc::Gone,
        }
    }

    fn tab_index(&self, id: TabId) -> Result<usize, IntentError> {
        self.tabs
            .iter()
            .position(|t| t.id == id)
            .ok_or(IntentError::Stale)
    }

    /// The tab index of a pane in a tab; parked panes are refused with
    /// `parked`, unknown ones are stale.
    fn in_tab(&self, pane: PaneId, parked: &str) -> Result<usize, IntentError> {
        match self.locate(pane) {
            Loc::Tab(i) => Ok(i),
            Loc::Tray(_) => Err(refused(parked)),
            Loc::Gone => Err(IntentError::Stale),
        }
    }

    /// Checks every invariant of the model: at least one tab unless ended
    /// (then nothing at all), an existing active tab, distinct tab ids,
    /// valid trees within the depth limit, every pane in exactly one tree
    /// or the tray, one record per pane and no other, jobs only for known
    /// panes, at most [`MAX_PARKED`] parked tasks.
    pub fn check(&self) -> Result<(), String> {
        if self.tabs.is_empty() {
            if self.tray.is_empty() && self.panes.is_empty() && self.jobs.is_empty() {
                return Ok(());
            }
            return Err("an ended layout holds panes".into());
        }
        if self.active >= self.tabs.len() {
            return Err(format!(
                "active {} of {} tabs",
                self.active,
                self.tabs.len()
            ));
        }
        let mut ids = BTreeSet::new();
        let mut seen = BTreeSet::new();
        for t in &self.tabs {
            if !ids.insert(t.id) {
                return Err(format!("tab {:?} twice", t.id));
            }
            t.tree.check()?;
            if t.tree.depth() > self.rules.max_depth {
                return Err(format!(
                    "tab {:?} deeper than {}",
                    t.id, self.rules.max_depth
                ));
            }
            for p in t.tree.panes() {
                if !seen.insert(p) {
                    return Err(format!("pane {p:?} twice"));
                }
            }
        }
        if self.tray.len() > MAX_PARKED {
            return Err("tray over its limit".into());
        }
        for c in &self.tray {
            if !seen.insert(c.pane) {
                return Err(format!("parked pane {:?} also elsewhere", c.pane));
            }
        }
        let recs: BTreeSet<PaneId> = self.panes.keys().copied().collect();
        if recs != seen {
            return Err("records do not match the panes".into());
        }
        if self.jobs.keys().any(|p| !seen.contains(p)) {
            return Err("jobs of an unknown pane".into());
        }
        if let Some((parked, repl)) = self.undo
            && (!seen.contains(&parked) || !seen.contains(&repl))
        {
            return Err("stale undo slot".into());
        }
        Ok(())
    }

    // ------------------------------------------------------------ markers

    /// A pane rang the bell (as the local window): its tray card's marker,
    /// or its tab's marker when the tab is not active. Returns whether a
    /// marker changed.
    pub fn note_bell(&mut self, pane: PaneId) -> bool {
        match self.locate(pane) {
            Loc::Tray(i) if !self.tray[i].bell => {
                self.tray[i].bell = true;
                true
            }
            Loc::Tab(i) if i != self.active && !self.tabs[i].bell => {
                self.tabs[i].bell = true;
                true
            }
            _ => false,
        }
    }

    /// A pane printed: its tray card's activity marker, or its tab's when
    /// the tab is not active and was hidden at least
    /// [`ACTIVITY_GRACE_MS`] ago. Returns whether a marker changed.
    pub fn note_activity(&mut self, pane: PaneId, now_ms: u64) -> bool {
        match self.locate(pane) {
            Loc::Tray(i) if !self.tray[i].activity => {
                self.tray[i].activity = true;
                true
            }
            Loc::Tab(i) if i != self.active => {
                let t = &mut self.tabs[i];
                let past = t
                    .hidden_since_ms
                    .is_none_or(|h| now_ms.saturating_sub(h) >= ACTIVITY_GRACE_MS);
                if past && !t.activity {
                    t.activity = true;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Sets a tab's progress (OSC 9;4 of its focused pane; percentages
    /// above 100 are clamped).
    pub fn set_tab_progress(&mut self, tab: TabId, p: Progress) -> bool {
        let p = match p {
            Progress::Normal(v) => Progress::Normal(v.min(100)),
            Progress::Error(v) => Progress::Error(v.min(100)),
            Progress::Paused(v) => Progress::Paused(v.min(100)),
            other => other,
        };
        match self.tabs.iter_mut().find(|t| t.id == tab) {
            Some(t) if t.progress != p => {
                t.progress = p;
                true
            }
            _ => false,
        }
    }

    /// A parked task's state changed (OSC 133 marks, exit; background-tasks
    /// 4.3): as the local window, a running task that finishes and a task
    /// whose program ends become unseen. `started_ms` is the command's
    /// start for a running state. Returns whether it changed.
    pub fn set_task_state(
        &mut self,
        pane: PaneId,
        state: TaskStateDoc,
        started_ms: Option<u64>,
    ) -> bool {
        let Some(c) = self.tray.iter_mut().find(|c| c.pane == pane) else {
            return false;
        };
        let before = (c.state, c.started_ms, c.unseen);
        let finished =
            c.state == TaskStateDoc::Running && matches!(state, TaskStateDoc::Done { .. });
        let ended = matches!(state, TaskStateDoc::Ended { .. })
            && !matches!(c.state, TaskStateDoc::Ended { .. });
        if finished || ended {
            c.unseen = true;
        }
        c.state = state;
        if let Some(s) = started_ms {
            c.started_ms = s;
        }
        before != (c.state, c.started_ms, c.unseen)
    }

    /// Sets a parked task's card title (sanitised, at most
    /// `park::TITLE_MAX_CHARS` characters).
    pub fn set_task_title(&mut self, pane: PaneId, title: &str) -> bool {
        let t = card_title(title);
        match self.tray.iter_mut().find(|c| c.pane == pane) {
            Some(c) if c.title != t => {
                c.title = t;
                true
            }
            _ => false,
        }
    }

    // ----------------------------------------------------------- geometry

    /// Every visible pane's rectangle for a session of `cols × rows` cells
    /// (`SplitTree::layout` with one-cell dividers, spec 5.3): the active
    /// tab's panes, or its zoomed pane alone at the whole area.
    #[must_use]
    pub fn cell_layout(&self, cols: u16, rows: u16) -> Vec<(PaneId, CellRect)> {
        let Some(t) = self.tabs.get(self.active) else {
            return Vec::new();
        };
        t.tree
            .layout(cell_bounds(cols, rows), &CELL_PARAMS)
            .panes
            .into_iter()
            .map(|(p, r)| (p, CellRect::from_rect(r)))
            .collect()
    }

    /// The active tab's dividers (one cell wide) with their split paths,
    /// for drawing and for `drag_divider`; none while zoomed.
    #[must_use]
    pub fn cell_dividers(&self, cols: u16, rows: u16) -> Vec<(SplitPath, CellRect)> {
        let Some(t) = self.tabs.get(self.active) else {
            return Vec::new();
        };
        t.tree
            .layout(cell_bounds(cols, rows), &CELL_PARAMS)
            .dividers
            .into_iter()
            .map(|(p, r)| (p, CellRect::from_rect(r)))
            .collect()
    }

    /// Every tab pane's grid size for a session of `cols × rows` (tab
    /// order, tree order): the unzoomed layout, except that a zoomed pane
    /// has the whole area (daily-driver 3.3: the others keep their sizes).
    /// Parked panes keep the size they had.
    #[must_use]
    pub fn pane_sizes(&self, cols: u16, rows: u16) -> Vec<(PaneId, (u16, u16))> {
        let bounds = cell_bounds(cols, rows);
        let full = (cols.max(1), rows.max(1));
        let mut out = Vec::new();
        for t in &self.tabs {
            for (p, r) in t.tree.layout_all(bounds, &CELL_PARAMS).panes {
                let size = if t.tree.zoomed == Some(p) {
                    full
                } else {
                    let c = CellRect::from_rect(r);
                    (c.cols, c.rows)
                };
                out.push((p, size));
            }
        }
        out
    }

    /// The resizes a session size change needs: one per tab pane, in tree
    /// order (spec 5.4).
    #[must_use]
    pub fn resize_all(&self, cols: u16, rows: u16) -> Vec<Effect> {
        self.pane_sizes(cols, rows)
            .into_iter()
            .map(|(pane, (cols, rows))| Effect::Resize { pane, cols, rows })
            .collect()
    }

    fn size_of(&self, pane: PaneId, ctx: &IntentCtx<'_>) -> (u16, u16) {
        self.pane_sizes(ctx.cols, ctx.rows)
            .into_iter()
            .find(|(p, _)| *p == pane)
            .map_or((ctx.cols.max(1), ctx.rows.max(1)), |(_, s)| s)
    }

    // ------------------------------------------------------------- intents

    /// Applies an intent (ids are this process's ids; spec 5.6) and returns
    /// the effects to carry out. On an error nothing changed.
    ///
    /// `RenameSession` and `SetSizePolicy` change session state the layout
    /// does not hold (the owner fills name and policy into the document):
    /// they are validated here and answered with no effects, and the owner
    /// applies them.
    pub fn apply(&mut self, i: &Intent, ctx: &IntentCtx<'_>) -> Result<Vec<Effect>, IntentError> {
        if self.tabs.is_empty() {
            return Err(refused("the session has ended"));
        }
        let sizes = self.pane_sizes(ctx.cols, ctx.rows);
        let focus = self.focused_pane();
        let mut fx = Vec::new();
        self.apply_inner(i, ctx, &mut fx)?;
        debug_assert_eq!(self.check(), Ok(()));
        Ok(self.finish(fx, &sizes, focus, ctx))
    }

    fn finish(
        &self,
        mut fx: Vec<Effect>,
        before: &[(PaneId, (u16, u16))],
        focus_before: Option<PaneId>,
        ctx: &IntentCtx<'_>,
    ) -> Vec<Effect> {
        if self.tabs.is_empty() {
            return fx;
        }
        let spawned: BTreeSet<PaneId> = fx
            .iter()
            .filter_map(|e| match e {
                Effect::Spawn { pane, .. } => Some(*pane),
                _ => None,
            })
            .collect();
        let before: BTreeMap<PaneId, (u16, u16)> = before.iter().copied().collect();
        for (p, s) in self.pane_sizes(ctx.cols, ctx.rows) {
            if !spawned.contains(&p) && before.get(&p) != Some(&s) {
                fx.push(Effect::Resize {
                    pane: p,
                    cols: s.0,
                    rows: s.1,
                });
            }
        }
        if let Some(to) = self.focused_pane()
            && Some(to) != focus_before
        {
            let from = focus_before.filter(|f| self.panes.contains_key(f));
            fx.push(Effect::FocusChanged { from, to });
        }
        fx
    }

    fn apply_inner(
        &mut self,
        i: &Intent,
        ctx: &IntentCtx<'_>,
        fx: &mut Vec<Effect>,
    ) -> Result<(), IntentError> {
        match i {
            Intent::NewTab(launch) => self.new_tab(launch.clone(), None, ctx, fx),
            Intent::CloseTab { tab, confirmed } => {
                let i = self.tab_index(core_tab(*tab))?;
                if !confirmed && let Some(t) = self.confirm_text(CloseWhat::Tab(i), ctx) {
                    return Err(IntentError::NeedsConfirm(t));
                }
                self.remove_tab(i, fx);
                Ok(())
            }
            Intent::GotoTab { tab } => {
                let i = self.tab_index(core_tab(*tab))?;
                self.select(i, ctx.now_ms);
                Ok(())
            }
            Intent::MoveTab { tab, index } => {
                let i = self.tab_index(core_tab(*tab))?;
                let j = usize::from(*index).min(self.tabs.len() - 1);
                if i != j {
                    let active = self.tabs[self.active].id;
                    let t = self.tabs.remove(i);
                    self.tabs.insert(j, t);
                    self.active = self.tabs.iter().position(|t| t.id == active).unwrap_or(0);
                }
                Ok(())
            }
            Intent::RenameTab { tab, name } => {
                let i = self.tab_index(core_tab(*tab))?;
                self.tabs[i].name = name
                    .as_deref()
                    .map(|n| text::sanitize(n, text::TITLE_MAX))
                    .filter(|n| !n.is_empty());
                Ok(())
            }
            Intent::DuplicateTab { tab } => {
                let i = self.tab_index(core_tab(*tab))?;
                let src = self.tabs[i].tree.focused;
                let launch = Launch {
                    profile: self.panes.get(&src).and_then(|r| r.profile.clone()),
                    cwd: None,
                    argv: None,
                };
                self.new_tab(launch, Some(src), ctx, fx)
            }
            Intent::Split { pane, axis, launch } => {
                self.split(core_pane(*pane), core_axis(*axis), launch, ctx, fx)
            }
            Intent::ClosePane { pane, confirmed } => {
                let p = core_pane(*pane);
                self.in_tab(p, "this pane is parked: dismiss it from the tray")?;
                if !confirmed && let Some(t) = self.confirm_text(CloseWhat::Pane(p), ctx) {
                    return Err(IntentError::NeedsConfirm(t));
                }
                self.remove_pane(p, ctx, fx);
                Ok(())
            }
            Intent::FocusPane { pane } => {
                let p = core_pane(*pane);
                let i = self.in_tab(p, "this pane is parked: restore it first")?;
                self.select(i, ctx.now_ms);
                let _ = self.tabs[i].tree.focus(p);
                Ok(())
            }
            Intent::FocusDirection { dir } => {
                let t = &mut self.tabs[self.active].tree;
                let layout = t.layout_all(ctx.bounds(), &CELL_PARAMS);
                let _ = t.focus_direction(core_dir(*dir), &layout);
                Ok(())
            }
            Intent::CyclePane { forward } => {
                self.tabs[self.active].tree.focus_cycle(*forward);
                Ok(())
            }
            Intent::ResizePane { dir } => {
                let _ = self.tabs[self.active].tree.resize(
                    core_dir(*dir),
                    1,
                    ctx.bounds(),
                    &CELL_PARAMS,
                );
                Ok(())
            }
            Intent::DragDivider { tab, path, pos } => {
                let i = self.tab_index(core_tab(*tab))?;
                let path = SplitPath(path.clone());
                if path.0.len() >= self.rules.max_depth
                    || self.tabs[i].tree.axis_at(&path).is_none()
                {
                    return Err(IntentError::Stale);
                }
                let _ = self.tabs[i].tree.drag_divider(
                    &path,
                    u32::from(*pos),
                    ctx.bounds(),
                    &CELL_PARAMS,
                );
                Ok(())
            }
            Intent::Equalize { tab } => {
                let i = self.tab_index(core_tab(*tab))?;
                self.tabs[i].tree.equalize();
                Ok(())
            }
            Intent::ToggleZoom { tab } => {
                let i = self.tab_index(core_tab(*tab))?;
                self.tabs[i].tree.toggle_zoom();
                Ok(())
            }
            Intent::Park { pane, reason } => self.park(core_pane(*pane), *reason, ctx, fx),
            Intent::RestoreParked { selector, how } => self.restore(*selector, *how, ctx, fx),
            Intent::DismissParked { pane } => {
                let p = core_pane(*pane);
                match self.locate(p) {
                    Loc::Tray(i) => {
                        self.tray.remove(i);
                        self.forget(p);
                        fx.push(Effect::End { pane: p });
                        Ok(())
                    }
                    Loc::Tab(_) => Err(refused("this pane is not parked")),
                    Loc::Gone => Err(IntentError::Stale),
                }
            }
            Intent::UndoPark { pane } => {
                let p = core_pane(*pane);
                match self.undo {
                    Some((parked, repl))
                        if parked == p
                            && matches!(self.locate(parked), Loc::Tray(_))
                            && matches!(self.locate(repl), Loc::Tab(_)) =>
                    {
                        self.undo = None;
                        self.swap_in(parked, repl, true, ctx, fx);
                        Ok(())
                    }
                    _ if !self.panes.contains_key(&p) => Err(IntentError::Stale),
                    _ => Err(refused("nothing to undo")),
                }
            }
            Intent::ToggleTraySeen => {
                for c in &mut self.tray {
                    c.unseen = false;
                    c.activity = false;
                    c.bell = false;
                }
                Ok(())
            }
            Intent::Job {
                pane,
                number,
                background,
            } => {
                let p = core_pane(*pane);
                self.in_tab(p, "this pane is parked: restore it first")?;
                let facts = (ctx.jobs)(p).ok_or_else(|| refused("the pane is not ready"))?;
                let Some(jobs) = self.jobs.get_mut(&p) else {
                    return Err(refused(
                        "the shell does not report jobs (needs shell integration in bash, zsh or fish)",
                    ));
                };
                let n = jobs
                    .check_typing(Some(*number), *background, facts)
                    .map_err(refused)?;
                jobs.used();
                fx.push(Effect::TypeJob {
                    pane: p,
                    bytes: crate::jobs::command_bytes(n, *background),
                });
                Ok(())
            }
            Intent::RespawnPane { pane } => {
                let p = core_pane(*pane);
                if !self.panes.contains_key(&p) {
                    return Err(IntentError::Stale);
                }
                if !ctx.exited(p) {
                    return Err(refused("the program in this pane is still running"));
                }
                fx.push(Effect::Respawn { pane: p });
                Ok(())
            }
            Intent::RenameSession { name } => {
                if text::is_session_name(name) {
                    Ok(())
                } else {
                    Err(refused(
                        "a session name is 1 to 64 letters, digits, '.', '_' or '-'",
                    ))
                }
            }
            Intent::SetSizePolicy { policy } => match policy {
                SizePolicy::Fixed { cols, rows }
                    if !(1..=4096).contains(cols) || !(1..=4096).contains(rows) =>
                {
                    Err(refused("a fixed size is 1 to 4096 columns and rows"))
                }
                _ => Ok(()),
            },
            Intent::SetMonitor {
                pane,
                activity,
                silence_s,
            } => {
                let r = self
                    .panes
                    .get_mut(&core_pane(*pane))
                    .ok_or(IntentError::Stale)?;
                r.monitor_activity = *activity;
                r.monitor_silence_s = *silence_s;
                Ok(())
            }
        }
    }

    // --------------------------------------------------------------- tabs

    /// Selects tab `i`: the old one starts its activity grace, the new
    /// one's markers clear (as the local window's `select_tab`).
    fn select(&mut self, i: usize, now_ms: u64) {
        if i >= self.tabs.len() || i == self.active {
            return;
        }
        if let Some(old) = self.tabs.get_mut(self.active) {
            old.hidden_since_ms = Some(now_ms);
        }
        self.active = i;
        let t = &mut self.tabs[i];
        t.hidden_since_ms = None;
        t.bell = false;
        t.activity = false;
    }

    /// Inserts a tab where `tabs.new_tab_position` says and selects it.
    fn insert_tab(&mut self, tab: LayoutTab, now_ms: u64) -> usize {
        let at = if self.rules.new_tab_after_current {
            self.active + 1
        } else {
            self.tabs.len()
        };
        self.tabs.insert(at, tab);
        if at <= self.active {
            self.active += 1;
        }
        self.select(at, now_ms);
        at
    }

    fn room_for(&self, tabs: usize, panes: usize) -> Result<(), IntentError> {
        if self.tabs.len() + tabs > self.rules.max_tabs {
            return Err(refused(format!(
                "a session holds at most {} tabs",
                self.rules.max_tabs
            )));
        }
        if self.panes.len() + panes > self.rules.max_panes {
            return Err(refused(format!(
                "a session holds at most {} panes",
                self.rules.max_panes
            )));
        }
        Ok(())
    }

    fn new_tab(
        &mut self,
        launch: Launch,
        inherit: Option<PaneId>,
        ctx: &IntentCtx<'_>,
        fx: &mut Vec<Effect>,
    ) -> Result<(), IntentError> {
        self.room_for(1, 1)?;
        let inherit = inherit.or_else(|| self.focused_pane());
        let pane = PaneId::next();
        self.panes.insert(
            pane,
            PaneRecord {
                profile: launch.profile.clone(),
                ..PaneRecord::default()
            },
        );
        let index = self.insert_tab(
            LayoutTab::new(TabId::next(), TabTree::single(pane)),
            ctx.now_ms,
        );
        fx.push(Effect::Spawn {
            pane,
            spec: SpawnSpec {
                launch,
                inherit_cwd_from: inherit,
                size: (ctx.cols.max(1), ctx.rows.max(1)),
            },
            place: Place::NewTab { index },
        });
        Ok(())
    }

    /// Closes tab `i`; the last tab ends the session (every pane, parked
    /// ones too).
    fn remove_tab(&mut self, i: usize, fx: &mut Vec<Effect>) {
        if self.tabs.len() == 1 {
            self.end_all(fx);
            return;
        }
        let was_active = i == self.active;
        let removed = self.tabs.remove(i);
        for p in removed.tree.panes() {
            self.forget(p);
            fx.push(Effect::End { pane: p });
        }
        if was_active {
            // The tab to the right takes its place, else the new last.
            self.active = i.min(self.tabs.len() - 1);
            let t = &mut self.tabs[self.active];
            t.hidden_since_ms = None;
            t.bell = false;
            t.activity = false;
        } else if i < self.active {
            self.active -= 1;
        }
    }

    fn end_all(&mut self, fx: &mut Vec<Effect>) {
        for p in self.pane_ids() {
            fx.push(Effect::End { pane: p });
        }
        self.tabs.clear();
        self.tray.clear();
        self.panes.clear();
        self.jobs.clear();
        self.undo = None;
        self.active = 0;
    }

    fn forget(&mut self, p: PaneId) {
        self.panes.remove(&p);
        self.jobs.remove(&p);
        if self.undo.is_some_and(|(a, b)| a == p || b == p) {
            self.undo = None;
        }
    }

    // -------------------------------------------------------------- panes

    fn split(
        &mut self,
        at: PaneId,
        axis: Axis,
        launch: &Launch,
        ctx: &IntentCtx<'_>,
        fx: &mut Vec<Effect>,
    ) -> Result<(), IntentError> {
        let i = self.in_tab(at, "this pane is parked: restore it first")?;
        self.room_for(0, 1)?;
        let new = PaneId::next();
        let mut probe = self.tabs[i].tree.clone();
        match probe.split(at, axis, new, ctx.bounds(), &CELL_PARAMS) {
            Ok(()) => {}
            Err(TreeError::TooSmall) => return Err(refused(TreeError::TooSmall.to_string())),
            Err(_) => return Err(refused("this pane cannot split")),
        }
        if probe.depth() > self.rules.max_depth {
            return Err(refused("too many nested splits"));
        }
        self.tabs[i].tree = probe;
        self.panes.insert(
            new,
            PaneRecord {
                profile: launch.profile.clone(),
                ..PaneRecord::default()
            },
        );
        let size = self.size_of(new, ctx);
        fx.push(Effect::Spawn {
            pane: new,
            spec: SpawnSpec {
                launch: launch.clone(),
                inherit_cwd_from: Some(at),
                size,
            },
            place: Place::Split { of: at, axis },
        });
        Ok(())
    }

    /// Removes a pane of a tab: its tab closes with its last pane; the
    /// session's last pane with tasks parked is replaced by the most
    /// recently parked one (background-tasks spec 6).
    fn remove_pane(&mut self, p: PaneId, ctx: &IntentCtx<'_>, fx: &mut Vec<Effect>) {
        let Loc::Tab(i) = self.locate(p) else {
            return;
        };
        if self.tabs[i].tree.is_single() {
            if self.tabs.len() == 1
                && let Some(parked) = self.resolve_last()
            {
                self.swap_in(parked, p, true, ctx, fx);
                return;
            }
            self.remove_tab(i, fx);
            return;
        }
        if self.tabs[i].tree.remove(p).is_ok() {
            self.forget(p);
            fx.push(Effect::End { pane: p });
        }
    }

    fn closes_session(&self, w: CloseWhat) -> bool {
        match w {
            CloseWhat::Tab(_) => self.tabs.len() == 1,
            CloseWhat::Pane(_) => {
                self.tabs.len() == 1 && self.tabs[0].tree.is_single() && self.tray.is_empty()
            }
        }
    }

    fn panes_of(&self, w: CloseWhat) -> Vec<PaneId> {
        if self.closes_session(w) {
            return self.pane_ids();
        }
        match w {
            CloseWhat::Pane(p) => vec![p],
            CloseWhat::Tab(i) => self.tabs[i].tree.panes(),
        }
    }

    /// Whether a pane still runs something (daily-driver 3.5 on the
    /// owner's host, or a running parked task).
    fn running(&self, p: PaneId, ctx: &IntentCtx<'_>) -> bool {
        !ctx.exited(p)
            && ((ctx.program_running)(p) == Some(true)
                || self
                    .tray_card(p)
                    .is_some_and(|c| c.state == TaskStateDoc::Running))
    }

    /// The sentence naming running parked tasks, if any.
    fn parked_confirm_text(&self, ctx: &IntentCtx<'_>) -> Option<String> {
        let names: Vec<&str> = self
            .tray
            .iter()
            .filter(|c| self.running(c.pane, ctx))
            .map(|c| c.title.as_str())
            .collect();
        if names.is_empty() {
            return None;
        }
        let shown: Vec<String> = names
            .iter()
            .take(NAMED_IN_CONFIRM)
            .map(|n| format!("\"{n}\""))
            .collect();
        let more = names.len().saturating_sub(NAMED_IN_CONFIRM);
        let list = if more > 0 {
            format!("{} and {more} more", shown.join(", "))
        } else {
            shown.join(", ")
        };
        let noun = if names.len() == 1 {
            "task is"
        } else {
            "tasks are"
        };
        Some(format!(
            "{} parked {noun} still running: {list}; closing the session ends them.",
            names.len()
        ))
    }

    /// The confirmation text for closing `w` when something runs in it
    /// (as the local window's close confirmation).
    fn confirm_text(&self, w: CloseWhat, ctx: &IntentCtx<'_>) -> Option<String> {
        let panes = self.panes_of(w);
        if !panes.iter().any(|p| self.running(*p, ctx)) {
            return None;
        }
        let place = match w {
            CloseWhat::Pane(_) => "this pane",
            CloseWhat::Tab(_) => "this tab",
        };
        let parked = self
            .closes_session(w)
            .then(|| self.parked_confirm_text(ctx))
            .flatten();
        let visible_running = panes
            .iter()
            .filter(|p| self.tray_card(**p).is_none())
            .any(|p| !ctx.exited(*p) && (ctx.program_running)(*p) == Some(true));
        Some(match parked {
            Some(p) if visible_running => format!("A program is still running in {place}. {p}"),
            Some(p) => p,
            None => format!("A program is still running in {place}. Closing it ends the program."),
        })
    }

    // ------------------------------------------------------------ parking

    /// A new card for `pane`, parked now from `tab`. The state follows the
    /// local rule as far as the layout knows the pane: ended when its
    /// program exited, running when a program runs in it or its shell does
    /// not report prompts, idle at a reported prompt. The owner refines
    /// state, start time and title with [`set_task_state`] and
    /// [`set_task_title`] from its pane state.
    ///
    /// [`set_task_state`]: Self::set_task_state
    /// [`set_task_title`]: Self::set_task_title
    fn fresh_card(&self, pane: PaneId, tab: TabId, ctx: &IntentCtx<'_>) -> TrayCard {
        let integrated = self.jobs.get(&pane).filter(|j| j.token.is_some());
        let state = if ctx.exited(pane) {
            TaskStateDoc::Ended {
                code: None,
                signal: None,
            }
        } else if (ctx.program_running)(pane) == Some(true) {
            TaskStateDoc::Running
        } else {
            match integrated {
                Some(j) if j.at_prompt => TaskStateDoc::Idle,
                _ => TaskStateDoc::Running,
            }
        };
        // The running command line, else the profile's name, else "pane"
        // (the local window also tries the pane's title, which the owner
        // knows: `set_task_title`).
        let title = integrated
            .and_then(|j| j.last_command.as_deref())
            .filter(|_| state == TaskStateDoc::Running)
            .or_else(|| self.panes.get(&pane).and_then(|r| r.profile.as_deref()))
            .map(card_title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "pane".into());
        TrayCard {
            pane,
            from_tab: tab,
            parked_ms: ctx.now_ms,
            started_ms: ctx.now_ms,
            state,
            bell: false,
            activity: false,
            unseen: false,
            title,
        }
    }

    fn park(
        &mut self,
        pane: PaneId,
        reason: ParkReason,
        ctx: &IntentCtx<'_>,
        fx: &mut Vec<Effect>,
    ) -> Result<(), IntentError> {
        let i = self.in_tab(pane, "this pane is already parked")?;
        if self.tray.len() >= MAX_PARKED {
            return Err(refused(TrayError::Full.to_string()));
        }
        if ctx.exited(pane) {
            return Err(refused(
                "The program in this pane has ended; close the pane instead",
            ));
        }
        self.room_for(0, 1)?;
        let tab = self.tabs[i].id;
        let card = self.fresh_card(pane, tab, ctx);
        let size = self.size_of(pane, ctx);
        let new = PaneId::next();
        if self.tabs[i].tree.replace(pane, new).is_err() {
            return Err(refused("this pane cannot be parked"));
        }
        let profile = self.panes.get(&pane).and_then(|r| r.profile.clone());
        self.panes.insert(
            new,
            PaneRecord {
                profile: profile.clone(),
                ..PaneRecord::default()
            },
        );
        self.tray.push(card);
        if reason == ParkReason::CtrlZ {
            self.undo = Some((pane, new));
        }
        fx.push(Effect::Spawn {
            pane: new,
            spec: SpawnSpec {
                launch: Launch {
                    profile,
                    cwd: None,
                    argv: None,
                },
                inherit_cwd_from: Some(pane),
                size,
            },
            place: Place::Replace { of: pane },
        });
        Ok(())
    }

    /// The most recently parked task.
    fn resolve_last(&self) -> Option<PaneId> {
        self.tray.iter().max_by_key(|c| c.parked_ms).map(|c| c.pane)
    }

    fn resolve(&self, sel: TaskSelector) -> Result<PaneId, IntentError> {
        if let TaskSelector::Pane(p) = sel {
            let p = core_pane(p);
            return match self.locate(p) {
                Loc::Tray(_) => Ok(p),
                Loc::Tab(_) => Err(refused("this pane is not parked")),
                Loc::Gone => Err(IntentError::Stale),
            };
        }
        if self.tray.is_empty() {
            return Err(refused("no parked tasks"));
        }
        match sel {
            TaskSelector::Last => self.resolve_last().ok_or(IntentError::Stale),
            TaskSelector::Position(n) => self
                .tray
                .get(usize::from(n).wrapping_sub(1))
                .map(|c| c.pane)
                .ok_or_else(|| refused(TrayError::NoTask.to_string())),
            TaskSelector::Pane(_) => Err(IntentError::Stale),
        }
    }

    /// An idle shell (background-tasks 5): its shell reports a prompt, no
    /// program runs in it, it has no live jobs.
    fn idle_shell(&self, p: PaneId, ctx: &IntentCtx<'_>) -> bool {
        !ctx.exited(p)
            && (ctx.program_running)(p) != Some(true)
            && self
                .jobs
                .get(&p)
                .is_some_and(|j| j.token.is_some() && j.at_prompt && j.live().next().is_none())
    }

    fn restore(
        &mut self,
        sel: TaskSelector,
        how: RestoreHow,
        ctx: &IntentCtx<'_>,
        fx: &mut Vec<Effect>,
    ) -> Result<(), IntentError> {
        let parked = self.resolve(sel)?;
        match how {
            RestoreHow::Replace => {
                let place = self.tabs[self.active].tree.focused;
                let close = self.rules.restore_close_idle && self.idle_shell(place, ctx);
                self.swap_in(parked, place, close, ctx, fx);
            }
            RestoreHow::Split => {
                let at = self.tabs[self.active].tree.focused;
                let mut probe = self.tabs[self.active].tree.clone();
                match probe.split(at, Axis::Horizontal, parked, ctx.bounds(), &CELL_PARAMS) {
                    Ok(()) => {}
                    Err(TreeError::TooSmall) => {
                        return Err(refused(TreeError::TooSmall.to_string()));
                    }
                    Err(_) => return Err(refused("the focused pane cannot split")),
                }
                if probe.depth() > self.rules.max_depth {
                    return Err(refused("too many nested splits"));
                }
                self.tray.retain(|c| c.pane != parked);
                self.tabs[self.active].tree = probe;
            }
            RestoreHow::Tab => {
                self.room_for(1, 0)?;
                self.tray.retain(|c| c.pane != parked);
                self.insert_tab(
                    LayoutTab::new(TabId::next(), TabTree::single(parked)),
                    ctx.now_ms,
                );
            }
        }
        if self.undo.is_some_and(|(p, _)| p == parked) {
            self.undo = None;
        }
        Ok(())
    }

    /// `parked` takes `place`'s leaf; `place` is ended (`close`) or parked
    /// in its turn (the two swap).
    fn swap_in(
        &mut self,
        parked: PaneId,
        place: PaneId,
        close: bool,
        ctx: &IntentCtx<'_>,
        fx: &mut Vec<Effect>,
    ) {
        let Loc::Tab(i) = self.locate(place) else {
            return;
        };
        let Some(k) = self.tray.iter().position(|c| c.pane == parked) else {
            return;
        };
        if self.tabs[i].tree.replace(place, parked).is_err() {
            return;
        }
        self.tray.remove(k);
        if close {
            self.forget(place);
            fx.push(Effect::End { pane: place });
        } else {
            let card = self.fresh_card(place, self.tabs[i].id, ctx);
            self.tray.push(card);
        }
    }

    // ----------------------------------------------------------- documents

    /// The document of this layout (`rev`, `daemon_now_ms`, session id,
    /// name, size and policy are filled in by the caller). Per-pane facts
    /// come from `meta`, except the profile and the monitors, which are
    /// the layout's own. Focus history is written most recent last.
    #[must_use]
    pub fn to_doc(&self, ids: &dyn WireIds, meta: &dyn Fn(PaneId) -> PaneFacts) -> LayoutDoc {
        let wp = |p: PaneId| wire::PaneId(ids.wire_pane(p));
        let tabs = self
            .tabs
            .iter()
            .map(|t| TabDoc {
                id: wire::TabId(ids.wire_tab(t.id)),
                name: t.name.clone(),
                root: node_to_doc(&t.tree.root, ids),
                focused: wp(t.tree.focused),
                zoomed: t.tree.zoomed.map(wp),
                history: t.tree.history.iter().rev().map(|p| wp(*p)).collect(),
                bell: t.bell,
                activity: t.activity,
                progress: t.progress,
            })
            .collect();
        let tray = self
            .tray
            .iter()
            .map(|c| TrayDoc {
                pane: wp(c.pane),
                from_tab: wire::TabId(ids.wire_tab(c.from_tab)),
                parked_ms: c.parked_ms,
                started_ms: c.started_ms,
                state: c.state,
                bell: c.bell,
                activity: c.activity,
                unseen: c.unseen,
                title: c.title.clone(),
            })
            .collect();
        let panes = self
            .pane_ids()
            .into_iter()
            .map(|p| {
                let mut f = meta(p);
                f.pane = wp(p);
                if let Some(r) = self.panes.get(&p) {
                    f.profile.clone_from(&r.profile);
                    f.monitor_activity = r.monitor_activity;
                    f.monitor_silence_s = r.monitor_silence_s;
                }
                f
            })
            .collect();
        LayoutDoc {
            rev: 0,
            daemon_now_ms: 0,
            session: wire::SessionId(0),
            name: String::new(),
            cols: 0,
            rows: 0,
            policy: SizePolicy::default(),
            tabs,
            active_tab: wire::TabId(self.active_tab().map_or(0, |t| ids.wire_tab(t))),
            tray,
            panes,
        }
    }

    /// Rebuilds a layout from a received document, validating it first
    /// (`LayoutDoc::validate`, then every tree and the whole model);
    /// refused whole if invalid. Jobs tables, the undo slot and the rules
    /// start empty and default.
    pub fn from_doc(doc: &LayoutDoc, ids: &mut dyn WireIds) -> Result<Self, LayoutError> {
        doc.validate(&hermitty_session_proto::Limits::default())
            .map_err(LayoutError::Invalid)?;
        let bad = |w: &'static str| LayoutError::Invalid(ProtoError::Layout(w));
        let mut tabs = Vec::with_capacity(doc.tabs.len());
        for t in &doc.tabs {
            let id = ids.tab(t.id.0);
            let root = node_from_doc(&t.root, ids);
            let focused = ids.pane(t.focused.0);
            let zoomed = t.zoomed.map(|z| ids.pane(z.0));
            let history = t.history.iter().rev().map(|h| ids.pane(h.0)).collect();
            let tree =
                TabTree::from_parts(root, focused, zoomed, history).map_err(|_| bad("tab tree"))?;
            tabs.push(LayoutTab {
                id,
                name: t.name.clone(),
                tree,
                bell: t.bell,
                activity: t.activity,
                progress: t.progress,
                hidden_since_ms: None,
            });
        }
        let active = doc
            .tabs
            .iter()
            .position(|t| t.id == doc.active_tab)
            .ok_or(bad("active tab"))?;
        let tray = doc
            .tray
            .iter()
            .map(|c| TrayCard {
                pane: ids.pane(c.pane.0),
                from_tab: ids.tab(c.from_tab.0),
                parked_ms: c.parked_ms,
                started_ms: c.started_ms,
                state: c.state,
                bell: c.bell,
                activity: c.activity,
                unseen: c.unseen,
                title: c.title.clone(),
            })
            .collect();
        let mut panes = BTreeMap::new();
        for f in &doc.panes {
            let p = ids.pane(f.pane.0);
            let rec = PaneRecord {
                profile: f.profile.clone(),
                monitor_activity: f.monitor_activity,
                monitor_silence_s: f.monitor_silence_s,
            };
            if panes.insert(p, rec).is_some() {
                return Err(bad("two panes map to one id"));
            }
        }
        let s = Self {
            tabs,
            active,
            tray,
            panes,
            jobs: BTreeMap::new(),
            undo: None,
            rules: LayoutRules::default(),
        };
        s.check().map_err(|_| bad("inconsistent layout"))?;
        Ok(s)
    }
}

fn cell_bounds(cols: u16, rows: u16) -> Rect {
    [0, 0, u32::from(cols.max(1)), u32::from(rows.max(1))]
}

fn card_title(s: &str) -> String {
    let clean = text::sanitize(s, text::TITLE_MAX);
    clean.chars().take(crate::park::TITLE_MAX_CHARS).collect()
}

fn core_pane(p: wire::PaneId) -> PaneId {
    PaneId(p.0)
}

fn core_tab(t: wire::TabId) -> TabId {
    TabId(t.0)
}

fn core_axis(a: pi::Axis) -> Axis {
    match a {
        pi::Axis::Horizontal => Axis::Horizontal,
        pi::Axis::Vertical => Axis::Vertical,
    }
}

fn wire_axis(a: Axis) -> pi::Axis {
    match a {
        Axis::Horizontal => pi::Axis::Horizontal,
        Axis::Vertical => pi::Axis::Vertical,
    }
}

fn core_dir(d: pi::Dir) -> Direction {
    match d {
        pi::Dir::Left => Direction::Left,
        pi::Dir::Right => Direction::Right,
        pi::Dir::Up => Direction::Up,
        pi::Dir::Down => Direction::Down,
    }
}

fn node_to_doc(n: &Node, ids: &dyn WireIds) -> pl::Node {
    match n {
        Node::Leaf(p) => pl::Node::Leaf(wire::PaneId(ids.wire_pane(*p))),
        Node::Split {
            axis,
            ratio,
            first,
            second,
        } => pl::Node::Split {
            axis: wire_axis(*axis),
            ratio_bits: ratio.to_bits(),
            first: Box::new(node_to_doc(first, ids)),
            second: Box::new(node_to_doc(second, ids)),
        },
    }
}

/// Recursion is bounded: the document was validated (depth at most
/// `Limits::layout_depth`).
fn node_from_doc(n: &pl::Node, ids: &mut dyn WireIds) -> Node {
    match n {
        pl::Node::Leaf(p) => Node::Leaf(ids.pane(p.0)),
        pl::Node::Split {
            axis,
            ratio_bits,
            first,
            second,
        } => Node::Split {
            axis: core_axis(*axis),
            ratio: pl::Node::ratio(*ratio_bits),
            first: Box::new(node_from_doc(first, ids)),
            second: Box::new(node_from_doc(second, ids)),
        },
    }
}

// --------------------------------------------------------------- revisions

/// A client's acceptance of layout documents (spec 5.6): a document is
/// used only when its revision is newer than the last one used from the
/// same daemon epoch; a new epoch (daemon restart or upgrade) starts over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RevisionGate {
    last: Option<(u64, u64)>,
}

impl RevisionGate {
    /// Whether to use a document of `rev` from daemon epoch `epoch`; if so
    /// it becomes the last one used.
    pub fn accept(&mut self, epoch: u64, rev: u64) -> bool {
        match self.last {
            Some((e, r)) if e == epoch && rev <= r => false,
            _ => {
                self.last = Some((epoch, rev));
                true
            }
        }
    }

    /// The last revision used, with its epoch.
    #[must_use]
    pub fn last(&self) -> Option<(u64, u64)> {
        self.last
    }
}

// ------------------------------------------------------------------ sizing

/// One attached client's view of the sizing policy (spec 5.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientArea {
    /// Available columns (after the client's chrome).
    pub cols: u16,
    /// Available rows.
    pub rows: u16,
    /// Cell size in pixels, `(0, 0)` unknown.
    pub cell_px: (u16, u16),
    /// Read-write role.
    pub read_write: bool,
    /// Follow mode (not independent).
    pub following: bool,
    /// Ordering of its last input or focus gain (larger is more recent).
    pub last_active: u64,
}

/// A session's size and the cell size the engines get (spec 5.3, 5.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionSize {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Cell pixels of the client that defines the size, `(0, 0)` unknown.
    pub cell_px: (u16, u16),
}

/// The session size under `policy` for the attached `clients` (spec 5.4).
/// With no clients the session keeps `last`.
///
/// - `smallest`: the minimum columns and rows over read-write following
///   clients (all clients when there are none such);
/// - `largest`: the maximum over the same set;
/// - `active`: the area of the read-write client most recently active
///   (any client when none is read-write);
/// - `fixed`: its size.
///
/// The cell size is that of the most recently active client of the set
/// the size came from (under `smallest` and `largest` columns and rows may
/// come from two clients; spec 5.3), for `fixed` the most recently active
/// read-write following client's. Sizes are clamped to 1 to 4096.
#[must_use]
pub fn session_size(policy: SizePolicy, clients: &[ClientArea], last: SessionSize) -> SessionSize {
    let clamp = |v: u16| v.clamp(1, 4096);
    if clients.is_empty() {
        return last;
    }
    let following: Vec<&ClientArea> = clients
        .iter()
        .filter(|c| c.read_write && c.following)
        .collect();
    let set: Vec<&ClientArea> = if following.is_empty() {
        clients.iter().collect()
    } else {
        following
    };
    let recent = |s: &[&ClientArea]| {
        s.iter()
            .copied()
            .max_by_key(|c| c.last_active)
            .copied()
            .unwrap_or_default()
    };
    match policy {
        SizePolicy::Smallest | SizePolicy::Largest => {
            let pick = |f: fn(u16, u16) -> u16, get: fn(&ClientArea) -> u16| {
                set.iter().map(|c| get(c)).reduce(f).unwrap_or(1)
            };
            let (cols, rows) = if policy == SizePolicy::Smallest {
                (pick(u16::min, |c| c.cols), pick(u16::min, |c| c.rows))
            } else {
                (pick(u16::max, |c| c.cols), pick(u16::max, |c| c.rows))
            };
            SessionSize {
                cols: clamp(cols),
                rows: clamp(rows),
                cell_px: recent(&set).cell_px,
            }
        }
        SizePolicy::Active => {
            let rw: Vec<&ClientArea> = clients.iter().filter(|c| c.read_write).collect();
            let c = if rw.is_empty() {
                recent(&clients.iter().collect::<Vec<_>>())
            } else {
                recent(&rw)
            };
            SessionSize {
                cols: clamp(c.cols),
                rows: clamp(c.rows),
                cell_px: c.cell_px,
            }
        }
        SizePolicy::Fixed { cols, rows } => SessionSize {
            cols: clamp(cols),
            rows: clamp(rows),
            cell_px: recent(&set).cell_px,
        },
    }
}

/// How one client shows a session (spec 5.3, 9.3, 10.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientView {
    /// The session cell shown at the client area's top-left corner.
    pub origin: (u16, u16),
    /// The part of the client area showing session cells (client
    /// coordinates; always at `(0, 0)`).
    pub shown: CellRect,
    /// Client areas left over (client larger than the session): drawn in
    /// `colors.letterbox`, without content.
    pub letterbox: Vec<CellRect>,
    /// The client is smaller than the session in some direction: it shows
    /// a viewport, with an edge marker.
    pub clipped: bool,
}

/// The view of a session of `session` cells in a client area of `client`
/// cells. When the client is smaller, the viewport keeps `prev_origin` as
/// far as possible and moves just enough to show `cursor` (the focused
/// pane's cursor, session cells).
#[must_use]
pub fn client_view(
    session: (u16, u16),
    client: (u16, u16),
    cursor: Option<(u16, u16)>,
    prev_origin: (u16, u16),
) -> ClientView {
    let axis = |s: u16, c: u16, cur: Option<u16>, prev: u16| -> u16 {
        if s <= c {
            return 0;
        }
        let max = s - c;
        let mut o = prev.min(max);
        if let Some(k) = cur {
            let k = k.min(s - 1);
            if k < o {
                o = k;
            } else if c > 0 && k >= o + c {
                o = k + 1 - c;
            }
        }
        o.min(max)
    };
    let origin = (
        axis(session.0, client.0, cursor.map(|c| c.0), prev_origin.0),
        axis(session.1, client.1, cursor.map(|c| c.1), prev_origin.1),
    );
    let shown = CellRect {
        x: 0,
        y: 0,
        cols: session.0.min(client.0),
        rows: session.1.min(client.1),
    };
    let mut letterbox = Vec::new();
    if client.0 > session.0 {
        letterbox.push(CellRect {
            x: session.0,
            y: 0,
            cols: client.0 - session.0,
            rows: client.1,
        });
    }
    if client.1 > session.1 {
        letterbox.push(CellRect {
            x: 0,
            y: session.1,
            cols: shown.cols,
            rows: client.1 - session.1,
        });
    }
    ClientView {
        origin,
        shown,
        letterbox,
        clipped: session.0 > client.0 || session.1 > client.1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobsToken, TypingFacts};
    use crate::layout::SplitTree;
    use hermitty_session_proto::Limits;
    use hermitty_session_proto::ids::Instance;
    use hermitty_vt_core::grid::PromptKind;

    // ------------------------------------------------------------ helpers

    fn not_running(_: PaneId) -> Option<bool> {
        Some(false)
    }
    fn no_facts(_: PaneId) -> Option<TypingFacts> {
        None
    }

    fn ctx(cols: u16, rows: u16) -> IntentCtx<'static> {
        IntentCtx {
            cols,
            rows,
            now_ms: 1_000_000,
            program_running: &not_running,
            jobs: &no_facts,
        }
    }

    fn exited_facts(_: PaneId) -> Option<TypingFacts> {
        Some(TypingFacts {
            cursor: (0, 0),
            alternate_screen: false,
            exited: true,
        })
    }

    fn wp(p: PaneId) -> wire::PaneId {
        wire::PaneId(p.0)
    }
    fn wt(t: TabId) -> wire::TabId {
        wire::TabId(t.0)
    }

    fn session(cols: u16, rows: u16) -> (SessionLayout, PaneId) {
        let (l, fx) = SessionLayout::start(Launch::default(), cols, rows);
        let Effect::Spawn { pane, spec, .. } = fx else {
            panic!("{fx:?}")
        };
        assert_eq!(spec.size, (cols, rows));
        (l, pane)
    }

    fn spawned(fx: &[Effect]) -> PaneId {
        fx.iter()
            .find_map(|e| match e {
                Effect::Spawn { pane, .. } => Some(*pane),
                _ => None,
            })
            .expect("a spawn")
    }

    fn ended(fx: &[Effect]) -> Vec<PaneId> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::End { pane } => Some(*pane),
                _ => None,
            })
            .collect()
    }

    fn split(l: &mut SessionLayout, p: PaneId, axis: pi::Axis) -> PaneId {
        let fx = l
            .apply(
                &Intent::Split {
                    pane: wp(p),
                    axis,
                    launch: Launch::default(),
                },
                &ctx(80, 24),
            )
            .unwrap();
        spawned(&fx)
    }

    fn park(l: &mut SessionLayout, p: PaneId, reason: ParkReason) -> PaneId {
        let fx = l
            .apply(
                &Intent::Park {
                    pane: wp(p),
                    reason,
                },
                &ctx(80, 24),
            )
            .unwrap();
        spawned(&fx)
    }

    fn facts(p: PaneId) -> PaneFacts {
        PaneFacts {
            pane: wp(p),
            instance: Instance(1),
            profile: None,
            program: "bash".into(),
            integrated: true,
            exited: None,
            command_since_ms: None,
            program_running: Some(false),
            monitor_activity: false,
            monitor_silence_s: 0,
        }
    }

    fn fill(d: &mut LayoutDoc) {
        d.rev = 1;
        d.daemon_now_ms = 2_000_000;
        d.name = "s".into();
        d.cols = 80;
        d.rows = 24;
    }

    fn doc_of(l: &SessionLayout) -> LayoutDoc {
        let mut d = l.to_doc(&IdentityIds, &facts);
        fill(&mut d);
        d
    }

    fn round_trip(l: &SessionLayout) {
        let d = doc_of(l);
        d.validate(&Limits::default()).unwrap();
        let back = SessionLayout::from_doc(&d, &mut IdentityIds).unwrap();
        assert_eq!(&back, l);
        assert_eq!(doc_of(&back), d);
    }

    /// xorshift64*: deterministic, so failures reproduce from the seed.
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

    // ------------------------------------------------------------- basics

    #[test]
    fn identity_ids_are_the_identity() {
        let mut ids = IdentityIds;
        assert_eq!(ids.pane(7), PaneId(7));
        assert_eq!(ids.tab(9), TabId(9));
        assert_eq!(ids.wire_pane(PaneId(7)), 7);
        assert_eq!(ids.wire_tab(TabId(9)), 9);
    }

    #[test]
    fn errors_map_to_outcomes() {
        assert_eq!(IntentError::Stale.outcome(), IntentOutcome::Stale);
        assert_eq!(
            IntentError::NeedsConfirm("x".into()).outcome(),
            IntentOutcome::NeedsConfirm("x".into())
        );
        assert_eq!(
            IntentError::Refused("a\x1bb".into()).outcome(),
            IntentOutcome::Failed("ab".into())
        );
        assert_eq!(
            outcome_of(&Ok(Vec::new()), 7),
            IntentOutcome::Applied { rev: 7 }
        );
        let long = IntentError::Refused("x".repeat(10_000)).outcome();
        assert!(matches!(long, IntentOutcome::Failed(t) if t.len() == text::MESSAGE_MAX));
    }

    #[test]
    fn start_gives_one_tab_of_one_full_size_pane() {
        let (l, p) = session(100, 30);
        l.check().unwrap();
        assert_eq!(l.tabs().len(), 1);
        assert_eq!(l.focused_pane(), Some(p));
        assert_eq!(
            l.cell_layout(100, 30),
            [(
                p,
                CellRect {
                    x: 0,
                    y: 0,
                    cols: 100,
                    rows: 30
                }
            )]
        );
        round_trip(&l);
    }

    // --------------------------------------------------------------- tabs

    #[test]
    fn new_tab_goes_to_the_end_or_after_current_and_is_selected() {
        let (mut l, p1) = session(80, 24);
        let fx = l
            .apply(&Intent::NewTab(Launch::default()), &ctx(80, 24))
            .unwrap();
        let p2 = spawned(&fx);
        assert!(matches!(
            fx[0],
            Effect::Spawn {
                spec: SpawnSpec {
                    inherit_cwd_from: Some(p),
                    size: (80, 24),
                    ..
                },
                place: Place::NewTab { index: 1 },
                ..
            } if p == p1
        ));
        assert_eq!(
            fx.last(),
            Some(&Effect::FocusChanged {
                from: Some(p1),
                to: p2
            })
        );
        assert_eq!(l.active_index(), 1);
        // Back to the first, then a new tab after the current one.
        let t1 = l.tabs()[0].id();
        l.apply(&Intent::GotoTab { tab: wt(t1) }, &ctx(80, 24))
            .unwrap();
        l.set_rules(LayoutRules {
            new_tab_after_current: true,
            ..LayoutRules::default()
        });
        let fx = l
            .apply(&Intent::NewTab(Launch::default()), &ctx(80, 24))
            .unwrap();
        let p3 = spawned(&fx);
        assert_eq!(
            l.tabs()
                .iter()
                .map(|t| t.tree().focused())
                .collect::<Vec<_>>(),
            [p1, p3, p2]
        );
        assert_eq!(l.active_index(), 1);
        round_trip(&l);
    }

    #[test]
    fn closing_tabs_moves_to_the_right_neighbour_and_the_last_ends_the_session() {
        let (mut l, _) = session(80, 24);
        for _ in 0..3 {
            l.apply(&Intent::NewTab(Launch::default()), &ctx(80, 24))
                .unwrap();
        }
        let ids: Vec<TabId> = l.tabs().iter().map(|t| t.id()).collect();
        // Select tab 1 and close it: tab 2 takes its place.
        l.apply(&Intent::GotoTab { tab: wt(ids[1]) }, &ctx(80, 24))
            .unwrap();
        let gone = l.tabs()[1].tree().panes();
        let fx = l
            .apply(
                &Intent::CloseTab {
                    tab: wt(ids[1]),
                    confirmed: false,
                },
                &ctx(80, 24),
            )
            .unwrap();
        assert_eq!(ended(&fx), gone);
        assert_eq!(l.active_tab(), Some(ids[2]));
        // Close the last tab while it is active: the new last is selected.
        l.apply(&Intent::GotoTab { tab: wt(ids[3]) }, &ctx(80, 24))
            .unwrap();
        l.apply(
            &Intent::CloseTab {
                tab: wt(ids[3]),
                confirmed: false,
            },
            &ctx(80, 24),
        )
        .unwrap();
        assert_eq!(l.active_tab(), Some(ids[2]));
        // A tab left of the active one: the active index follows.
        l.apply(
            &Intent::CloseTab {
                tab: wt(ids[0]),
                confirmed: false,
            },
            &ctx(80, 24),
        )
        .unwrap();
        assert_eq!(l.active_tab(), Some(ids[2]));
        assert_eq!(l.active_index(), 0);
        // Park something, then close the last tab: everything ends (the
        // parked task may run: confirmed).
        let p = l.focused_pane().unwrap();
        let repl = park(&mut l, p, ParkReason::User);
        let fx = l
            .apply(
                &Intent::CloseTab {
                    tab: wt(ids[2]),
                    confirmed: true,
                },
                &ctx(80, 24),
            )
            .unwrap();
        assert_eq!(ended(&fx), [repl, p]);
        assert!(l.is_empty());
        l.check().unwrap();
        assert!(l.cell_layout(80, 24).is_empty());
        assert_eq!(
            l.apply(&Intent::ToggleTraySeen, &ctx(80, 24)),
            Err(IntentError::Refused("the session has ended".into()))
        );
    }

    #[test]
    fn closing_asks_first_when_a_program_runs() {
        let (mut l, p1) = session(80, 24);
        let p2 = split(&mut l, p1, pi::Axis::Horizontal);
        let busy = move |p: PaneId| Some(p == p2);
        let c = IntentCtx {
            program_running: &busy,
            ..ctx(80, 24)
        };
        let tab = l.active_tab().unwrap();
        let before = l.clone();
        let r = l.apply(
            &Intent::ClosePane {
                pane: wp(p2),
                confirmed: false,
            },
            &c,
        );
        assert_eq!(
            r,
            Err(IntentError::NeedsConfirm(
                "A program is still running in this pane. Closing it ends the program.".into()
            ))
        );
        assert_eq!(l, before, "nothing changed");
        let r = l.apply(
            &Intent::CloseTab {
                tab: wt(tab),
                confirmed: false,
            },
            &c,
        );
        assert!(matches!(r, Err(IntentError::NeedsConfirm(t)) if t.contains("this tab")));
        // An idle pane closes without a question.
        let fx = l
            .apply(
                &Intent::ClosePane {
                    pane: wp(p1),
                    confirmed: false,
                },
                &c,
            )
            .unwrap();
        assert_eq!(ended(&fx), [p1]);
        // The ended pane's sibling grows and takes focus.
        assert!(fx.contains(&Effect::Resize {
            pane: p2,
            cols: 80,
            rows: 24
        }));
        assert_eq!(l.focused_pane(), Some(p2));
        // An exited program does not count.
        let c2 = IntentCtx {
            program_running: &busy,
            jobs: &exited_facts,
            ..ctx(80, 24)
        };
        let fx = l
            .apply(
                &Intent::ClosePane {
                    pane: wp(p2),
                    confirmed: false,
                },
                &c2,
            )
            .unwrap();
        assert_eq!(ended(&fx), [p2]);
        assert!(l.is_empty());
    }

    #[test]
    fn closing_the_last_pane_restores_the_most_recent_parked_task() {
        let (mut l, p1) = session(80, 24);
        let r1 = park(&mut l, p1, ParkReason::User);
        // A second park later.
        let c = IntentCtx {
            now_ms: 2_000_000,
            ..ctx(80, 24)
        };
        let fx = l
            .apply(
                &Intent::Park {
                    pane: wp(r1),
                    reason: ParkReason::User,
                },
                &c,
            )
            .unwrap();
        let r2 = spawned(&fx);
        assert_eq!(
            l.tray().iter().map(|c| c.pane()).collect::<Vec<_>>(),
            [p1, r1]
        );
        // Running parked tasks are named when the session would end: p1
        // runs a program; r1 is at a prompt its shell reported.
        l.set_jobs(r1, idle_jobs());
        l.set_task_state(r1, TaskStateDoc::Idle, None);
        let busy = move |p: PaneId| Some(p == p1);
        let cb = IntentCtx {
            program_running: &busy,
            ..ctx(80, 24)
        };
        let tab = l.active_tab().unwrap();
        let r = l.apply(
            &Intent::CloseTab {
                tab: wt(tab),
                confirmed: false,
            },
            &cb,
        );
        assert!(
            matches!(&r, Err(IntentError::NeedsConfirm(t)) if t == "1 parked task is still running: \"pane\"; closing the session ends them."),
            "{r:?}"
        );
        // Closing the last pane: r1 (parked last) comes back instead.
        let fx = l
            .apply(
                &Intent::ClosePane {
                    pane: wp(r2),
                    confirmed: true,
                },
                &ctx(80, 24),
            )
            .unwrap();
        assert_eq!(ended(&fx), [r2]);
        assert_eq!(l.focused_pane(), Some(r1));
        assert_eq!(l.tray().iter().map(|c| c.pane()).collect::<Vec<_>>(), [p1]);
        assert!(fx.contains(&Effect::FocusChanged { from: None, to: r1 }));
        round_trip(&l);
    }

    #[test]
    fn goto_clears_markers_and_move_and_rename_follow_the_rules() {
        let (mut l, p1) = session(80, 24);
        let fx = l
            .apply(&Intent::NewTab(Launch::default()), &ctx(80, 24))
            .unwrap();
        let p2 = spawned(&fx);
        let (t1, t2) = (l.tabs()[0].id(), l.tabs()[1].id());
        // Tab 1 is hidden now: a bell marks it at once, activity only
        // after the grace.
        assert!(l.note_bell(p1));
        assert!(!l.note_bell(p2), "the active tab gets no marker");
        assert!(!l.note_activity(p1, 1_000_000 + 1_999));
        assert!(l.note_activity(p1, 1_000_000 + 2_000));
        assert!(l.tab(t1).unwrap().bell() && l.tab(t1).unwrap().activity());
        round_trip(&l);
        l.apply(&Intent::GotoTab { tab: wt(t1) }, &ctx(80, 24))
            .unwrap();
        assert!(!l.tab(t1).unwrap().bell() && !l.tab(t1).unwrap().activity());
        // Move: clamped, the active tab follows.
        l.apply(
            &Intent::MoveTab {
                tab: wt(t1),
                index: 99,
            },
            &ctx(80, 24),
        )
        .unwrap();
        assert_eq!(
            l.tabs().iter().map(|t| t.id()).collect::<Vec<_>>(),
            [t2, t1]
        );
        assert_eq!(l.active_tab(), Some(t1));
        // Rename: sanitised; empty removes the name.
        l.apply(
            &Intent::RenameTab {
                tab: wt(t2),
                name: Some("logs\x1b[31m\u{202e}".into()),
            },
            &ctx(80, 24),
        )
        .unwrap();
        assert_eq!(l.tab(t2).unwrap().name(), Some("logs[31m"));
        l.apply(
            &Intent::RenameTab {
                tab: wt(t2),
                name: Some("\x07".into()),
            },
            &ctx(80, 24),
        )
        .unwrap();
        assert_eq!(l.tab(t2).unwrap().name(), None);
        assert_eq!(
            l.apply(
                &Intent::GotoTab {
                    tab: wire::TabId(u64::MAX)
                },
                &ctx(80, 24)
            ),
            Err(IntentError::Stale)
        );
        round_trip(&l);
    }

    #[test]
    fn duplicate_tab_runs_the_focused_panes_profile_in_its_directory() {
        let (mut l, p1) = session(80, 24);
        l.set_profile(p1, Some("work".into()));
        let tab = l.active_tab().unwrap();
        let fx = l
            .apply(&Intent::DuplicateTab { tab: wt(tab) }, &ctx(80, 24))
            .unwrap();
        let Effect::Spawn { pane, spec, place } = &fx[0] else {
            panic!("{fx:?}")
        };
        assert_eq!(spec.launch.profile.as_deref(), Some("work"));
        assert_eq!(spec.inherit_cwd_from, Some(p1));
        assert_eq!(*place, Place::NewTab { index: 1 });
        assert_eq!(
            l.pane_record(*pane).unwrap().profile.as_deref(),
            Some("work")
        );
        assert_eq!(l.focused_pane(), Some(*pane));
    }

    // -------------------------------------------------------------- splits

    #[test]
    fn split_focuses_the_new_pane_ends_zoom_and_resizes_the_old_one() {
        let (mut l, p1) = session(81, 24);
        let tab = l.active_tab().unwrap();
        let launch = Launch {
            profile: Some("p".into()),
            cwd: None,
            argv: Some(vec!["top".into()]),
        };
        let fx = l
            .apply(
                &Intent::Split {
                    pane: wp(p1),
                    axis: pi::Axis::Horizontal,
                    launch: launch.clone(),
                },
                &ctx(81, 24),
            )
            .unwrap();
        let p2 = spawned(&fx);
        assert_eq!(
            fx,
            [
                Effect::Spawn {
                    pane: p2,
                    spec: SpawnSpec {
                        launch,
                        inherit_cwd_from: Some(p1),
                        size: (40, 24),
                    },
                    place: Place::Split {
                        of: p1,
                        axis: Axis::Horizontal
                    },
                },
                Effect::Resize {
                    pane: p1,
                    cols: 40,
                    rows: 24
                },
                Effect::FocusChanged {
                    from: Some(p1),
                    to: p2
                },
            ]
        );
        // One-cell divider between them.
        assert_eq!(
            l.cell_dividers(81, 24),
            [(
                SplitPath(vec![]),
                CellRect {
                    x: 40,
                    y: 0,
                    cols: 1,
                    rows: 24
                }
            )]
        );
        // Zoom: the zoomed pane gets the whole area, the other keeps its
        // size; a split ends the zoom.
        let fx = l
            .apply(&Intent::ToggleZoom { tab: wt(tab) }, &ctx(81, 24))
            .unwrap();
        assert_eq!(
            fx,
            [Effect::Resize {
                pane: p2,
                cols: 81,
                rows: 24
            }]
        );
        assert_eq!(l.cell_layout(81, 24).len(), 1);
        assert!(l.cell_dividers(81, 24).is_empty());
        round_trip(&l);
        let p3 = split(&mut l, p2, pi::Axis::Vertical);
        assert_eq!(l.tabs()[0].tree().zoomed(), None);
        assert_eq!(l.focused_pane(), Some(p3));
    }

    #[test]
    fn splits_are_refused_when_too_small_or_too_deep() {
        let (mut l, p1) = session(4, 1);
        let r = l.apply(
            &Intent::Split {
                pane: wp(p1),
                axis: pi::Axis::Horizontal,
                launch: Launch::default(),
            },
            &ctx(4, 1),
        );
        assert_eq!(
            r,
            Err(IntentError::Refused(
                "not enough room for another pane".into()
            ))
        );
        let (mut l, p1) = session(200, 100);
        l.set_rules(LayoutRules {
            max_depth: 3,
            ..LayoutRules::default()
        });
        let p2 = split(&mut l, p1, pi::Axis::Horizontal);
        let _p3 = split(&mut l, p2, pi::Axis::Vertical);
        let before = l.clone();
        let r = l.apply(
            &Intent::Split {
                pane: wp(p2),
                axis: pi::Axis::Horizontal,
                launch: Launch::default(),
            },
            &ctx(80, 24),
        );
        assert_eq!(
            r,
            Err(IntentError::Refused("too many nested splits".into()))
        );
        assert_eq!(l, before);
        assert_eq!(
            l.apply(
                &Intent::Split {
                    pane: wire::PaneId(u64::MAX),
                    axis: pi::Axis::Vertical,
                    launch: Launch::default(),
                },
                &ctx(80, 24)
            ),
            Err(IntentError::Stale)
        );
        // Pane limit.
        l.set_rules(LayoutRules {
            max_panes: 3,
            ..LayoutRules::default()
        });
        assert!(matches!(
            l.apply(&Intent::NewTab(Launch::default()), &ctx(80, 24)),
            Err(IntentError::Refused(_))
        ));
    }

    #[test]
    fn drag_divider_sets_the_leading_edge_in_cells_and_stale_paths_are_refused() {
        let (mut l, p1) = session(81, 24);
        let tab = l.active_tab().unwrap();
        let p2 = split(&mut l, p1, pi::Axis::Horizontal);
        let c = ctx(81, 24);
        let fx = l
            .apply(
                &Intent::DragDivider {
                    tab: wt(tab),
                    path: vec![],
                    pos: 20,
                },
                &c,
            )
            .unwrap();
        assert_eq!(
            fx,
            [
                Effect::Resize {
                    pane: p1,
                    cols: 20,
                    rows: 24
                },
                Effect::Resize {
                    pane: p2,
                    cols: 60,
                    rows: 24
                }
            ]
        );
        assert_eq!(l.cell_dividers(81, 24)[0].1.x, 20);
        for path in [vec![true], vec![false; 5000]] {
            assert_eq!(
                l.apply(
                    &Intent::DragDivider {
                        tab: wt(tab),
                        path,
                        pos: 3,
                    },
                    &c
                ),
                Err(IntentError::Stale)
            );
        }
        // Resize by one cell (the focused pane is the right one: its left
        // divider moves left), equalize back.
        l.apply(&Intent::ResizePane { dir: pi::Dir::Left }, &c)
            .unwrap();
        assert_eq!(l.cell_dividers(81, 24)[0].1.x, 19);
        l.apply(&Intent::Equalize { tab: wt(tab) }, &c).unwrap();
        assert_eq!(l.cell_dividers(81, 24)[0].1.x, 40);
    }

    #[test]
    fn focus_pane_in_another_tab_selects_it_and_parked_panes_are_refused() {
        let (mut l, p1) = session(80, 24);
        let fx = l
            .apply(&Intent::NewTab(Launch::default()), &ctx(80, 24))
            .unwrap();
        let p2 = spawned(&fx);
        let fx = l
            .apply(&Intent::FocusPane { pane: wp(p1) }, &ctx(80, 24))
            .unwrap();
        assert_eq!(
            fx,
            [Effect::FocusChanged {
                from: Some(p2),
                to: p1
            }]
        );
        let r = park(&mut l, p1, ParkReason::User);
        assert_eq!(l.focused_pane(), Some(r));
        assert!(matches!(
            l.apply(&Intent::FocusPane { pane: wp(p1) }, &ctx(80, 24)),
            Err(IntentError::Refused(_))
        ));
        assert!(matches!(
            l.apply(
                &Intent::ClosePane {
                    pane: wp(p1),
                    confirmed: true
                },
                &ctx(80, 24)
            ),
            Err(IntentError::Refused(_))
        ));
    }

    // ------------------------------------------------------------ parking

    #[test]
    fn park_replaces_the_pane_with_a_shell_of_its_profile_in_the_same_slot() {
        let (mut l, p1) = session(81, 24);
        let p2 = split(&mut l, p1, pi::Axis::Horizontal);
        l.set_profile(p2, Some("dev".into()));
        let busy = |_: PaneId| Some(true);
        let c = IntentCtx {
            program_running: &busy,
            ..ctx(81, 24)
        };
        let before = l.cell_layout(81, 24);
        let fx = l
            .apply(
                &Intent::Park {
                    pane: wp(p2),
                    reason: ParkReason::User,
                },
                &c,
            )
            .unwrap();
        let r = spawned(&fx);
        assert_eq!(
            fx,
            [
                Effect::Spawn {
                    pane: r,
                    spec: SpawnSpec {
                        launch: Launch {
                            profile: Some("dev".into()),
                            cwd: None,
                            argv: None
                        },
                        inherit_cwd_from: Some(p2),
                        size: (40, 24),
                    },
                    place: Place::Replace { of: p2 },
                },
                Effect::FocusChanged {
                    from: Some(p2),
                    to: r
                },
            ]
        );
        let swap = |p: PaneId| if p == p2 { r } else { p };
        assert_eq!(
            l.cell_layout(81, 24),
            before
                .iter()
                .map(|(p, c)| (swap(*p), *c))
                .collect::<Vec<_>>()
        );
        let card = l.tray_card(p2).unwrap();
        assert_eq!(card.state(), TaskStateDoc::Running);
        assert_eq!(card.parked_ms(), 1_000_000);
        assert_eq!(Some(card.from_tab()), l.active_tab());
        assert!(l.set_task_title(p2, "make -j8\x1b"));
        assert_eq!(l.tray_card(p2).unwrap().title(), "make -j8");
        // Finishing makes it unseen; looking at the tray clears it.
        assert!(l.set_task_state(p2, TaskStateDoc::Done { exit: Some(0) }, None));
        assert!(l.tray_card(p2).unwrap().unseen());
        assert!(l.note_bell(p2) && l.note_activity(p2, 0));
        round_trip(&l);
        l.apply(&Intent::ToggleTraySeen, &ctx(81, 24)).unwrap();
        let card = l.tray_card(p2).unwrap();
        assert!(!card.unseen() && !card.bell() && !card.activity());
        // An ended program is unseen whatever the state before.
        assert!(l.set_task_state(
            p2,
            TaskStateDoc::Ended {
                code: Some(1),
                signal: None
            },
            None
        ));
        assert!(l.tray_card(p2).unwrap().unseen());
        assert_eq!(
            l.apply(
                &Intent::Park {
                    pane: wp(p2),
                    reason: ParkReason::User
                },
                &ctx(81, 24)
            ),
            Err(IntentError::Refused("this pane is already parked".into()))
        );
    }

    #[test]
    fn park_is_refused_for_ended_panes_and_a_full_tray() {
        let (mut l, p1) = session(80, 24);
        let c = IntentCtx {
            jobs: &exited_facts,
            ..ctx(80, 24)
        };
        assert!(matches!(
            l.apply(
                &Intent::Park {
                    pane: wp(p1),
                    reason: ParkReason::User
                },
                &c
            ),
            Err(IntentError::Refused(t)) if t.contains("has ended")
        ));
        let mut p = p1;
        for _ in 0..MAX_PARKED {
            p = park(&mut l, p, ParkReason::User);
        }
        assert_eq!(
            l.apply(
                &Intent::Park {
                    pane: wp(p),
                    reason: ParkReason::User
                },
                &ctx(80, 24)
            ),
            Err(IntentError::Refused(TrayError::Full.to_string()))
        );
        round_trip(&l);
    }

    fn idle_jobs() -> PaneJobs {
        let mut j = PaneJobs::with_token(JobsToken::from_text("0123456789abcdef0123456789abcdef"));
        j.mark(PromptKind::PromptStart, None);
        j
    }

    #[test]
    fn restore_in_place_closes_an_idle_shell_or_swaps() {
        let (mut l, p1) = session(80, 24);
        let r = park(&mut l, p1, ParkReason::User);
        // Not known to be an idle shell: the two swap.
        let fx = l
            .apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Last,
                    how: RestoreHow::Replace,
                },
                &ctx(80, 24),
            )
            .unwrap();
        assert!(ended(&fx).is_empty());
        assert_eq!(l.focused_pane(), Some(p1));
        assert_eq!(l.tray().iter().map(|c| c.pane()).collect::<Vec<_>>(), [r]);
        // Swap back: p1 is not an idle shell either.
        l.set_jobs(r, idle_jobs());
        let back = l
            .apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Pane(wp(r)),
                    how: RestoreHow::Replace,
                },
                &ctx(80, 24),
            )
            .unwrap();
        assert!(ended(&back).is_empty());
        assert_eq!(l.focused_pane(), Some(r));
        // Now `r`, an idle shell at a prompt, is replaced: it closes.
        let fx = l
            .apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Position(1),
                    how: RestoreHow::Replace,
                },
                &ctx(80, 24),
            )
            .unwrap();
        assert_eq!(ended(&fx), [r]);
        assert!(l.tray().is_empty());
        // `restore_replaces = "park"` swaps even an idle shell.
        let r2 = park(&mut l, p1, ParkReason::User);
        l.set_jobs(r2, idle_jobs());
        l.set_rules(LayoutRules {
            restore_close_idle: false,
            ..LayoutRules::default()
        });
        let fx = l
            .apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Last,
                    how: RestoreHow::Replace,
                },
                &ctx(80, 24),
            )
            .unwrap();
        assert!(ended(&fx).is_empty());
        assert_eq!(l.tray_card(r2).unwrap().state(), TaskStateDoc::Idle);
        // Selectors.
        assert_eq!(
            l.apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Position(9),
                    how: RestoreHow::Replace
                },
                &ctx(80, 24)
            ),
            Err(IntentError::Refused("no such parked task".into()))
        );
        assert_eq!(
            l.apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Pane(wire::PaneId(u64::MAX)),
                    how: RestoreHow::Replace
                },
                &ctx(80, 24)
            ),
            Err(IntentError::Stale)
        );
        round_trip(&l);
    }

    #[test]
    fn restore_in_a_split_or_a_new_tab() {
        let (mut l, p1) = session(81, 24);
        let r = park(&mut l, p1, ParkReason::User);
        let fx = l
            .apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Last,
                    how: RestoreHow::Split,
                },
                &ctx(81, 24),
            )
            .unwrap();
        assert_eq!(l.tabs()[0].tree().panes(), [r, p1]);
        assert_eq!(l.focused_pane(), Some(p1));
        assert!(fx.contains(&Effect::Resize {
            pane: r,
            cols: 40,
            rows: 24
        }));
        assert!(fx.contains(&Effect::Resize {
            pane: p1,
            cols: 40,
            rows: 24
        }));
        let r2 = park(&mut l, p1, ParkReason::User);
        l.apply(
            &Intent::RestoreParked {
                selector: TaskSelector::Pane(wp(p1)),
                how: RestoreHow::Tab,
            },
            &ctx(81, 24),
        )
        .unwrap();
        assert_eq!(l.tabs().len(), 2);
        assert_eq!(l.focused_pane(), Some(p1));
        assert_eq!(l.tabs()[0].tree().panes(), [r, r2]);
        assert!(l.tray().is_empty());
        assert_eq!(
            l.apply(
                &Intent::RestoreParked {
                    selector: TaskSelector::Last,
                    how: RestoreHow::Tab
                },
                &ctx(81, 24)
            ),
            Err(IntentError::Refused("no parked tasks".into()))
        );
        round_trip(&l);
    }

    #[test]
    fn dismiss_ends_the_parked_pane_and_undo_reverses_a_ctrl_z_park() {
        let (mut l, p1) = session(80, 24);
        let r = park(&mut l, p1, ParkReason::User);
        assert_eq!(
            l.apply(&Intent::UndoPark { pane: wp(p1) }, &ctx(80, 24)),
            Err(IntentError::Refused("nothing to undo".into()))
        );
        let fx = l
            .apply(&Intent::DismissParked { pane: wp(p1) }, &ctx(80, 24))
            .unwrap();
        assert_eq!(fx, [Effect::End { pane: p1 }]);
        assert_eq!(
            l.apply(&Intent::DismissParked { pane: wp(r) }, &ctx(80, 24)),
            Err(IntentError::Refused("this pane is not parked".into()))
        );
        // Ctrl+Z park, then the double press: the replacement ends and the
        // parked pane is back in its slot with focus.
        let r2 = park(&mut l, r, ParkReason::CtrlZ);
        let fx = l
            .apply(&Intent::UndoPark { pane: wp(r) }, &ctx(80, 24))
            .unwrap();
        assert_eq!(
            fx,
            [
                Effect::End { pane: r2 },
                // Back from the tray: its grid size is set again.
                Effect::Resize {
                    pane: r,
                    cols: 80,
                    rows: 24
                },
                Effect::FocusChanged { from: None, to: r }
            ]
        );
        assert!(l.tray().is_empty());
        assert_eq!(
            l.apply(&Intent::UndoPark { pane: wp(r) }, &ctx(80, 24)),
            Err(IntentError::Refused("nothing to undo".into()))
        );
    }

    // --------------------------------------------------------------- jobs

    fn at_prompt_facts(_: PaneId) -> Option<TypingFacts> {
        Some(TypingFacts {
            cursor: (10, 2),
            alternate_screen: false,
            exited: false,
        })
    }

    #[test]
    fn jobs_are_typed_only_at_a_fresh_empty_prompt() {
        const T: &str = "0123456789abcdef0123456789abcdef";
        let (mut l, p1) = session(80, 24);
        let c = IntentCtx {
            jobs: &at_prompt_facts,
            ..ctx(80, 24)
        };
        let job = Intent::Job {
            pane: wp(p1),
            number: 1,
            background: false,
        };
        assert!(
            matches!(l.apply(&job, &c), Err(IntentError::Refused(t)) if t.contains("does not report jobs"))
        );
        let mut j = PaneJobs::with_token(JobsToken::from_text(T));
        j.mark(PromptKind::CommandEnd, None);
        j.report(format!("jobs;{T};1:s:vim").as_bytes()).unwrap();
        j.mark(PromptKind::PromptStart, None);
        j.mark(PromptKind::CommandStart, Some((10, 2)));
        l.set_jobs(p1, j);
        let fx = l.apply(&job, &c).unwrap();
        assert_eq!(
            fx,
            [Effect::TypeJob {
                pane: p1,
                bytes: b"fg %1\r".to_vec()
            }]
        );
        // Used: the next one needs a new prompt.
        assert!(
            matches!(l.apply(&job, &c), Err(IntentError::Refused(t)) if t.contains("out of date"))
        );
        // Jobs never enter the document.
        let d = doc_of(&l);
        let back = SessionLayout::from_doc(&d, &mut IdentityIds).unwrap();
        assert!(back.jobs(p1).is_none());
        assert_eq!(back, l);
    }

    #[test]
    fn respawn_only_for_ended_panes_and_session_intents_are_validated() {
        let (mut l, p1) = session(80, 24);
        assert!(matches!(
            l.apply(&Intent::RespawnPane { pane: wp(p1) }, &ctx(80, 24)),
            Err(IntentError::Refused(_))
        ));
        let c = IntentCtx {
            jobs: &exited_facts,
            ..ctx(80, 24)
        };
        assert_eq!(
            l.apply(&Intent::RespawnPane { pane: wp(p1) }, &c),
            Ok(vec![Effect::Respawn { pane: p1 }])
        );
        assert_eq!(
            l.apply(
                &Intent::RenameSession {
                    name: "work-2".into()
                },
                &ctx(80, 24)
            ),
            Ok(vec![])
        );
        assert!(
            l.apply(&Intent::RenameSession { name: "a b".into() }, &ctx(80, 24))
                .is_err()
        );
        assert!(
            l.apply(
                &Intent::SetSizePolicy {
                    policy: SizePolicy::Fixed { cols: 0, rows: 5 }
                },
                &ctx(80, 24)
            )
            .is_err()
        );
        assert_eq!(
            l.apply(
                &Intent::SetSizePolicy {
                    policy: SizePolicy::Largest
                },
                &ctx(80, 24)
            ),
            Ok(vec![])
        );
        l.apply(
            &Intent::SetMonitor {
                pane: wp(p1),
                activity: true,
                silence_s: 30,
            },
            &ctx(80, 24),
        )
        .unwrap();
        let d = doc_of(&l);
        assert!(d.panes[0].monitor_activity);
        assert_eq!(d.panes[0].monitor_silence_s, 30);
        round_trip(&l);
    }

    // ------------------------------------------------------------ geometry

    /// Panes and one-cell dividers tile the session exactly, without
    /// overlap, for random trees.
    #[test]
    fn cell_layout_tiles_the_session_with_one_cell_dividers() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..200 {
            let cols = 4 + rng.below(200) as u16;
            let rows = 2 + rng.below(80) as u16;
            let (mut l, p) = session(cols, rows);
            let mut panes = vec![p];
            for _ in 0..rng.below(12) {
                let at = panes[rng.below(panes.len() as u64) as usize];
                let axis = if rng.below(2) == 0 {
                    pi::Axis::Horizontal
                } else {
                    pi::Axis::Vertical
                };
                if let Ok(fx) = l.apply(
                    &Intent::Split {
                        pane: wp(at),
                        axis,
                        launch: Launch::default(),
                    },
                    &ctx(cols, rows),
                ) {
                    panes.push(spawned(&fx));
                }
            }
            let cells = l.cell_layout(cols, rows);
            let divs = l.cell_dividers(cols, rows);
            assert_eq!(cells.len(), panes.len());
            assert_eq!(divs.len(), panes.len() - 1);
            let mut grid = vec![0u8; usize::from(cols) * usize::from(rows)];
            for r in cells
                .iter()
                .map(|(_, r)| r)
                .chain(divs.iter().map(|(_, r)| r))
            {
                assert!(r.cols >= 1 && r.rows >= 1);
                for y in r.y..r.y + r.rows {
                    for x in r.x..r.x + r.cols {
                        grid[usize::from(y) * usize::from(cols) + usize::from(x)] += 1;
                    }
                }
            }
            assert!(grid.iter().all(|c| *c == 1), "{cols}x{rows}: {cells:?}");
            for (_, r) in &divs {
                assert!(r.cols == 1 || r.rows == 1);
            }
            // Pane sizes are the cell rectangles.
            let sizes = l.pane_sizes(cols, rows);
            for (p, r) in &cells {
                assert!(sizes.contains(&(*p, (r.cols, r.rows))));
            }
        }
    }

    #[test]
    fn hidden_tabs_keep_their_pane_sizes_and_resize_all_covers_every_pane() {
        let (mut l, p1) = session(81, 24);
        let p2 = split(&mut l, p1, pi::Axis::Horizontal);
        l.apply(&Intent::NewTab(Launch::default()), &ctx(81, 24))
            .unwrap();
        let sizes = l.pane_sizes(81, 24);
        assert!(sizes.contains(&(p1, (40, 24))) && sizes.contains(&(p2, (40, 24))));
        let all = l.resize_all(161, 24);
        assert_eq!(all.len(), 3);
        assert!(all.contains(&Effect::Resize {
            pane: p1,
            cols: 80,
            rows: 24
        }));
    }

    #[test]
    fn sizing_policies() {
        let c = |cols, rows, rw, following, last_active, px: u16| ClientArea {
            cols,
            rows,
            cell_px: (px, px * 2),
            read_write: rw,
            following,
            last_active,
        };
        let last = SessionSize {
            cols: 77,
            rows: 22,
            cell_px: (1, 2),
        };
        assert_eq!(session_size(SizePolicy::Smallest, &[], last), last);
        let clients = [
            c(100, 30, true, true, 1, 8),
            c(120, 25, true, true, 3, 9),
            c(60, 10, false, true, 9, 10), // read-only: ignored
            c(50, 50, true, false, 8, 11), // independent: ignored
        ];
        assert_eq!(
            session_size(SizePolicy::Smallest, &clients, last),
            SessionSize {
                cols: 100,
                rows: 25,
                cell_px: (9, 18)
            }
        );
        assert_eq!(
            session_size(SizePolicy::Largest, &clients, last),
            SessionSize {
                cols: 120,
                rows: 30,
                cell_px: (9, 18)
            }
        );
        // Active: the read-write client most recently active.
        assert_eq!(
            session_size(SizePolicy::Active, &clients, last),
            SessionSize {
                cols: 50,
                rows: 50,
                cell_px: (11, 22)
            }
        );
        assert_eq!(
            session_size(SizePolicy::Fixed { cols: 80, rows: 24 }, &clients, last),
            SessionSize {
                cols: 80,
                rows: 24,
                cell_px: (9, 18)
            }
        );
        // Only read-only clients: they count.
        let ro = [c(70, 20, false, true, 1, 7), c(90, 15, false, true, 2, 6)];
        assert_eq!(
            session_size(SizePolicy::Smallest, &ro, last),
            SessionSize {
                cols: 70,
                rows: 15,
                cell_px: (6, 12)
            }
        );
        assert_eq!(session_size(SizePolicy::Active, &ro, last).cols, 90);
        // Clamped.
        let tiny = [c(0, 0, true, true, 1, 0)];
        assert_eq!(
            session_size(SizePolicy::Smallest, &tiny, last),
            SessionSize {
                cols: 1,
                rows: 1,
                cell_px: (0, 0)
            }
        );
    }

    #[test]
    fn larger_clients_letterbox_and_smaller_ones_follow_the_cursor() {
        let v = client_view((80, 24), (100, 30), None, (0, 0));
        assert_eq!(v.origin, (0, 0));
        assert!(!v.clipped);
        assert_eq!(
            v.shown,
            CellRect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24
            }
        );
        assert_eq!(
            v.letterbox,
            [
                CellRect {
                    x: 80,
                    y: 0,
                    cols: 20,
                    rows: 30
                },
                CellRect {
                    x: 0,
                    y: 24,
                    cols: 80,
                    rows: 6
                }
            ]
        );
        let v = client_view((80, 24), (80, 24), Some((79, 23)), (0, 0));
        assert!(v.letterbox.is_empty() && !v.clipped);
        // Smaller: the viewport moves just enough to show the cursor.
        let v = client_view((200, 50), (80, 24), Some((100, 10)), (0, 0));
        assert!(v.clipped);
        assert_eq!(v.origin, (21, 0));
        let v2 = client_view((200, 50), (80, 24), Some((90, 49)), v.origin);
        assert_eq!(v2.origin, (21, 26));
        let v3 = client_view((200, 50), (80, 24), Some((5, 30)), v2.origin);
        assert_eq!(v3.origin, (5, 26));
        // Wider but shorter.
        let v = client_view((80, 50), (100, 24), Some((0, 49)), (0, 0));
        assert_eq!(v.origin, (0, 26));
        assert_eq!(
            v.letterbox,
            [CellRect {
                x: 80,
                y: 0,
                cols: 20,
                rows: 24
            }]
        );
    }

    #[test]
    fn tray_times_are_relative_to_the_daemons_clock() {
        let (mut l, p1) = session(80, 24);
        park(&mut l, p1, ParkReason::User);
        l.set_task_state(p1, TaskStateDoc::Running, Some(940_000));
        let d = doc_of(&l);
        assert_eq!(d.tray[0].parked_ms, 1_000_000);
        assert_eq!(d.tray[0].started_ms, 940_000);
        let back = SessionLayout::from_doc(&d, &mut IdentityIds).unwrap();
        let card = back.tray_card(p1).unwrap();
        // The client's own clock never enters: daemon_now − started plus
        // the time since receipt.
        assert_eq!(
            task_elapsed(card.started_ms(), d.daemon_now_ms, Duration::from_secs(5)),
            Duration::from_millis(2_000_000 - 940_000 + 5_000)
        );
        assert_eq!(
            task_elapsed(5_000, 1_000, Duration::ZERO),
            Duration::ZERO,
            "a start after the daemon's now saturates"
        );
        assert_eq!(card.task_state(), TaskState::Running);
        for s in [
            TaskStateDoc::Running,
            TaskStateDoc::Idle,
            TaskStateDoc::Done { exit: Some(3) },
            TaskStateDoc::Ended {
                code: None,
                signal: Some(9),
            },
        ] {
            assert_eq!(task_state_to_doc(task_state_from_doc(s)), s);
        }
    }

    #[test]
    fn revision_gate_takes_only_newer_documents_per_epoch() {
        let mut g = RevisionGate::default();
        assert!(g.accept(1, 5));
        assert!(!g.accept(1, 5));
        assert!(!g.accept(1, 4));
        assert!(g.accept(1, 6));
        assert!(g.accept(2, 1), "a new daemon epoch starts over");
        assert_eq!(g.last(), Some((2, 1)));
    }

    // ----------------------------------------------------------- documents

    /// A client mapping: fresh local ids for wire ids.
    #[derive(Default)]
    struct Fresh {
        panes: BTreeMap<u64, PaneId>,
        tabs: BTreeMap<u64, TabId>,
    }
    impl WireIds for Fresh {
        fn pane(&mut self, w: u64) -> PaneId {
            *self.panes.entry(w).or_insert_with(PaneId::next)
        }
        fn tab(&mut self, w: u64) -> TabId {
            *self.tabs.entry(w).or_insert_with(TabId::next)
        }
        fn wire_pane(&self, p: PaneId) -> u64 {
            self.panes
                .iter()
                .find(|(_, v)| **v == p)
                .map_or(0, |(k, _)| *k)
        }
        fn wire_tab(&self, t: TabId) -> u64 {
            self.tabs
                .iter()
                .find(|(_, v)| **v == t)
                .map_or(0, |(k, _)| *k)
        }
    }

    /// A broken mapping: every wire pane id to one pane.
    struct Collide;
    impl WireIds for Collide {
        fn pane(&mut self, _: u64) -> PaneId {
            PaneId(1)
        }
        fn tab(&mut self, w: u64) -> TabId {
            TabId(w)
        }
        fn wire_pane(&self, p: PaneId) -> u64 {
            p.0
        }
        fn wire_tab(&self, t: TabId) -> u64 {
            t.0
        }
    }

    fn rich_layout() -> SessionLayout {
        let c = ctx(120, 40);
        let (mut l, p1) = session(120, 40);
        let p2 = split(&mut l, p1, pi::Axis::Horizontal);
        let p3 = split(&mut l, p2, pi::Axis::Vertical);
        let tab = l.active_tab().unwrap();
        l.apply(
            &Intent::DragDivider {
                tab: wt(tab),
                path: vec![],
                pos: 33,
            },
            &c,
        )
        .unwrap();
        l.apply(&Intent::FocusPane { pane: wp(p2) }, &c).unwrap();
        l.apply(&Intent::ToggleZoom { tab: wt(tab) }, &c).unwrap();
        l.apply(
            &Intent::RenameTab {
                tab: wt(tab),
                name: Some("build".into()),
            },
            &c,
        )
        .unwrap();
        l.set_tab_progress(tab, Progress::Normal(150));
        park(&mut l, p3, ParkReason::User);
        l.apply(&Intent::NewTab(Launch::default()), &c).unwrap();
        l.set_profile(p1, Some("ops".into()));
        l
    }

    #[test]
    fn documents_restore_splits_zoom_focus_history_and_parked_panes_exactly() {
        let l = rich_layout();
        assert_eq!(l.tabs()[0].progress(), Progress::Normal(100));
        round_trip(&l);
        // A client with its own ids: the same structure, and the document
        // it would write back is the daemon's.
        let d = doc_of(&l);
        let mut ids = Fresh::default();
        let c = SessionLayout::from_doc(&d, &mut ids).unwrap();
        assert_eq!(c.tabs().len(), 2);
        assert_eq!(c.tray().len(), 1);
        let mut back = c.to_doc(&ids, &|p| facts(PaneId(ids.wire_pane(p))));
        fill(&mut back);
        assert_eq!(back, d);
        // The client's cell layout is the daemon's (same rules).
        let map = |p: PaneId| PaneId(ids.wire_pane(p));
        assert_eq!(
            c.cell_layout(120, 40)
                .into_iter()
                .map(|(p, r)| (map(p), r))
                .collect::<Vec<_>>(),
            l.cell_layout(120, 40)
        );
        // History on the wire is most recent last.
        let h: Vec<u64> = l.tabs()[0]
            .tree()
            .history()
            .iter()
            .rev()
            .map(|p| p.0)
            .collect();
        assert_eq!(d.tabs[0].history.iter().map(|p| p.0).collect::<Vec<_>>(), h);
    }

    fn set_ratio(d: &mut LayoutDoc, bits: u32) {
        if let pl::Node::Split { ratio_bits, .. } = &mut d.tabs[0].root {
            *ratio_bits = bits;
        }
    }

    #[test]
    fn hostile_documents_are_refused_whole() {
        let good = doc_of(&rich_layout());
        type Mutation = Box<dyn Fn(&mut LayoutDoc)>;
        let bad: Vec<(&str, Mutation)> = vec![
            ("no tabs", Box::new(|d| d.tabs.clear())),
            ("active", Box::new(|d| d.active_tab = wire::TabId(u64::MAX))),
            (
                "dup tab",
                Box::new(|d| {
                    let id = d.tabs[0].id;
                    d.tabs[1].id = id;
                }),
            ),
            (
                "pane twice",
                Box::new(|d| d.tabs[1].root = d.tabs[0].root.clone()),
            ),
            (
                "focus outside",
                Box::new(|d| d.tabs[0].focused = d.tabs[1].focused),
            ),
            (
                "zoom outside",
                Box::new(|d| d.tabs[0].zoomed = Some(d.tabs[1].focused)),
            ),
            (
                "history outside",
                Box::new(|d| {
                    let p = d.tabs[1].focused;
                    d.tabs[0].history.push(p);
                }),
            ),
            (
                "history twice",
                Box::new(|d| {
                    let p = d.tabs[0].focused;
                    d.tabs[0].history = vec![p, p];
                }),
            ),
            ("ratio nan", Box::new(|d| set_ratio(d, f32::NAN.to_bits()))),
            ("ratio 0", Box::new(|d| set_ratio(d, 0f32.to_bits()))),
            ("ratio 1", Box::new(|d| set_ratio(d, 1f32.to_bits()))),
            (
                "ratio inf",
                Box::new(|d| set_ratio(d, f32::INFINITY.to_bits())),
            ),
            (
                "parked also in a tab",
                Box::new(|d| d.tray[0].pane = d.tabs[1].focused),
            ),
            (
                "card title",
                Box::new(|d| d.tray[0].title = "\x1b]0;x\x07".into()),
            ),
            (
                "too many parked",
                Box::new(|d| {
                    for k in 0..20 {
                        let mut c = d.tray[0].clone();
                        c.pane = wire::PaneId((1 << 40) | k);
                        d.tray.push(c);
                        let mut f = d.panes[0].clone();
                        f.pane = wire::PaneId((1 << 40) | k);
                        d.panes.push(f);
                    }
                }),
            ),
            (
                "facts missing",
                Box::new(|d| {
                    d.panes.pop();
                }),
            ),
            (
                "facts extra",
                Box::new(|d| {
                    let mut f = d.panes[0].clone();
                    f.pane = wire::PaneId(1 << 50);
                    d.panes.push(f);
                }),
            ),
            (
                "deep tree",
                Box::new(|d| {
                    let mut n = pl::Node::Leaf(wire::PaneId(1 << 60));
                    let mut f = d.panes[0].clone();
                    f.pane = wire::PaneId(1 << 60);
                    d.panes.push(f);
                    for k in 0..100u64 {
                        let leaf = wire::PaneId((1 << 61) + k);
                        let mut f = d.panes[0].clone();
                        f.pane = leaf;
                        d.panes.push(f);
                        n = pl::Node::Split {
                            axis: pi::Axis::Vertical,
                            ratio_bits: 0.5f32.to_bits(),
                            first: Box::new(pl::Node::Leaf(leaf)),
                            second: Box::new(n),
                        };
                    }
                    d.tabs[1].root = n;
                }),
            ),
            ("name", Box::new(|d| d.name = "a b".into())),
            ("size", Box::new(|d| d.cols = 0)),
            (
                "tab name",
                Box::new(|d| d.tabs[0].name = Some("\u{202e}evil".into())),
            ),
            (
                "progress",
                Box::new(|d| d.tabs[0].progress = Progress::Error(101)),
            ),
        ];
        for (what, f) in bad {
            let mut d = good.clone();
            f(&mut d);
            assert!(
                SessionLayout::from_doc(&d, &mut IdentityIds).is_err(),
                "{what} accepted"
            );
        }
        // A mapping that folds ids together is caught too.
        assert!(SessionLayout::from_doc(&good, &mut Collide).is_err());
        assert!(SessionLayout::from_doc(&good, &mut IdentityIds).is_ok());
    }

    /// Mutated documents: whatever `from_doc` accepts is a consistent
    /// layout that writes the same document back.
    #[test]
    fn random_document_mutations_are_refused_or_consistent() {
        let good = doc_of(&rich_layout());
        let bytes = postcard::to_stdvec(&good).unwrap();
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut accepted = 0;
        for _ in 0..3000 {
            let mut b = bytes.clone();
            for _ in 0..=rng.below(3) {
                let i = rng.below(b.len() as u64) as usize;
                b[i] = rng.next() as u8;
            }
            let Ok(d) = postcard::from_bytes::<LayoutDoc>(&b) else {
                continue;
            };
            if let Ok(l) = SessionLayout::from_doc(&d, &mut IdentityIds) {
                accepted += 1;
                l.check().unwrap();
                let mut back = l.to_doc(&IdentityIds, &|p| {
                    d.panes.iter().find(|f| f.pane.0 == p.0).cloned().unwrap()
                });
                back.rev = d.rev;
                back.daemon_now_ms = d.daemon_now_ms;
                back.session = d.session;
                back.name.clone_from(&d.name);
                back.cols = d.cols;
                back.rows = d.rows;
                back.policy = d.policy;
                // Facts are reordered into tree order; compare as sets.
                let mut a = back.panes.clone();
                let mut e = d.panes.clone();
                a.sort_by_key(|f| f.pane);
                e.sort_by_key(|f| f.pane);
                assert_eq!(a, e);
                back.panes.clone_from(&d.panes);
                assert_eq!(back, d);
            }
        }
        assert!(accepted > 0);
    }

    // ---------------------------------------------------------- properties

    fn random_intent(l: &SessionLayout, rng: &mut Rng) -> Intent {
        let panes = l.pane_ids();
        let pane = |rng: &mut Rng| {
            if rng.below(20) == 0 {
                wire::PaneId(u64::MAX - rng.below(3))
            } else {
                wp(panes[rng.below(panes.len() as u64) as usize])
            }
        };
        let tab = |rng: &mut Rng| {
            if rng.below(20) == 0 {
                wire::TabId(u64::MAX)
            } else {
                wt(l.tabs()[rng.below(l.tabs().len() as u64) as usize].id())
            }
        };
        let dir = |rng: &mut Rng| match rng.below(4) {
            0 => pi::Dir::Left,
            1 => pi::Dir::Right,
            2 => pi::Dir::Up,
            _ => pi::Dir::Down,
        };
        let axis = |rng: &mut Rng| {
            if rng.below(2) == 0 {
                pi::Axis::Horizontal
            } else {
                pi::Axis::Vertical
            }
        };
        match rng.below(24) {
            0 => Intent::NewTab(Launch::default()),
            1 => Intent::CloseTab {
                tab: tab(rng),
                confirmed: rng.below(2) == 0,
            },
            2 => Intent::GotoTab { tab: tab(rng) },
            3 => Intent::MoveTab {
                tab: tab(rng),
                index: rng.below(6) as u16,
            },
            4 => Intent::RenameTab {
                tab: tab(rng),
                name: Some(format!("t{}", rng.below(9))),
            },
            5 => Intent::DuplicateTab { tab: tab(rng) },
            6 | 7 => Intent::Split {
                pane: pane(rng),
                axis: axis(rng),
                launch: Launch::default(),
            },
            8 => Intent::ClosePane {
                pane: pane(rng),
                confirmed: rng.below(2) == 0,
            },
            9 => Intent::FocusPane { pane: pane(rng) },
            10 => Intent::FocusDirection { dir: dir(rng) },
            11 => Intent::CyclePane {
                forward: rng.below(2) == 0,
            },
            12 => Intent::ResizePane { dir: dir(rng) },
            13 => {
                let len = rng.below(4) as usize;
                Intent::DragDivider {
                    tab: tab(rng),
                    path: (0..len).map(|_| rng.below(2) == 0).collect(),
                    pos: rng.below(200) as u16,
                }
            }
            14 => Intent::Equalize { tab: tab(rng) },
            15 => Intent::ToggleZoom { tab: tab(rng) },
            16 | 17 => Intent::Park {
                pane: pane(rng),
                reason: if rng.below(2) == 0 {
                    ParkReason::User
                } else {
                    ParkReason::CtrlZ
                },
            },
            18 => Intent::RestoreParked {
                selector: match rng.below(3) {
                    0 => TaskSelector::Last,
                    1 => TaskSelector::Position(1 + rng.below(4) as u16),
                    _ => TaskSelector::Pane(pane(rng)),
                },
                how: match rng.below(3) {
                    0 => RestoreHow::Replace,
                    1 => RestoreHow::Split,
                    _ => RestoreHow::Tab,
                },
            },
            19 => Intent::DismissParked { pane: pane(rng) },
            20 => Intent::UndoPark { pane: pane(rng) },
            21 => Intent::ToggleTraySeen,
            22 => Intent::SetMonitor {
                pane: pane(rng),
                activity: rng.below(2) == 0,
                silence_s: rng.below(100) as u32,
            },
            _ => Intent::Job {
                pane: pane(rng),
                number: 1,
                background: false,
            },
        }
    }

    /// Any sequence of intents keeps every invariant, changes nothing when
    /// refused, gives effects consistent with the new state, and survives
    /// the document round trip after every step.
    #[test]
    fn any_intent_sequence_keeps_the_invariants_and_round_trips() {
        for seed in 1..=60u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let cols = 20 + rng.below(140) as u16;
            let rows = 5 + rng.below(50) as u16;
            let (mut l, _) = session(cols, rows);
            for step in 0..250u64 {
                if l.is_empty() {
                    break;
                }
                let i = random_intent(&l, &mut rng);
                let busy_bit = rng.below(2) == 0;
                let busy = move |p: PaneId| Some(busy_bit && p.0.is_multiple_of(3));
                let c = IntentCtx {
                    cols,
                    rows,
                    now_ms: 1_000 * step,
                    program_running: &busy,
                    jobs: &no_facts,
                };
                let before = l.clone();
                let r = l.apply(&i, &c);
                let at = format!("seed {seed} step {step} {i:?}");
                l.check().unwrap_or_else(|e| panic!("{at}: {e}"));
                match &r {
                    Err(_) => assert_eq!(l, before, "{at}"),
                    Ok(fx) => {
                        for e in fx {
                            match e {
                                Effect::Spawn { pane, spec, .. } => {
                                    assert!(l.contains_pane(*pane), "{at}");
                                    assert!(spec.size.0 >= 1 && spec.size.1 >= 1, "{at}");
                                }
                                Effect::End { pane } => assert!(!l.contains_pane(*pane), "{at}"),
                                Effect::Resize { pane, .. } => {
                                    assert!(l.tab_of(*pane).is_some(), "{at}");
                                }
                                Effect::FocusChanged { to, .. } => {
                                    assert_eq!(l.focused_pane(), Some(*to), "{at}");
                                }
                                Effect::TypeJob { .. } | Effect::Respawn { .. } => {}
                            }
                        }
                    }
                }
                if !l.is_empty() {
                    round_trip(&l);
                }
            }
        }
    }

    // --------------------------------------------- the local window model

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Split(usize, Axis),
        Close(usize),
        Focus(usize),
        Dir(Direction),
        Cycle(bool),
        Resize(Direction),
        Drag(u16),
        Equalize,
        Zoom,
        Park(usize),
    }

    fn wire_dir(d: Direction) -> pi::Dir {
        match d {
            Direction::Left => pi::Dir::Left,
            Direction::Right => pi::Dir::Right,
            Direction::Up => pi::Dir::Up,
            Direction::Down => pi::Dir::Down,
        }
    }

    /// The same operations on the local window's `SplitTree` and on a
    /// session layout give the same tree, ratios, focus, zoom and cell
    /// rectangles after every step: zoom, focus movement and pane
    /// switching behave exactly as in local windows.
    #[test]
    fn intents_match_the_local_window_model() {
        let dirs = [
            Direction::Left,
            Direction::Right,
            Direction::Up,
            Direction::Down,
        ];
        for seed in 1..=80u64 {
            let mut rng = Rng(seed.wrapping_mul(0xd1b5_4a32_d192_ed03) | 1);
            let cols = 10 + rng.below(190) as u16;
            let rows = 3 + rng.below(60) as u16;
            let bounds = [0, 0, u32::from(cols), u32::from(rows)];
            let (mut l, p) = session(cols, rows);
            let tab = l.active_tab().unwrap();
            let mut local = SplitTree::single(p);
            let c = ctx(cols, rows);
            for step in 0..300u32 {
                let panes = local.panes();
                let n = panes.len() as u64;
                let op = match rng.below(11) {
                    0 | 1 => Op::Split(
                        rng.below(n) as usize,
                        if rng.below(2) == 0 {
                            Axis::Horizontal
                        } else {
                            Axis::Vertical
                        },
                    ),
                    2 => Op::Close(rng.below(n) as usize),
                    3 => Op::Focus(rng.below(n) as usize),
                    4 | 5 => Op::Dir(dirs[rng.below(4) as usize]),
                    6 => Op::Cycle(rng.below(2) == 0),
                    7 => Op::Resize(dirs[rng.below(4) as usize]),
                    8 => Op::Drag(rng.below(u64::from(cols)) as u16),
                    9 => {
                        if rng.below(2) == 0 {
                            Op::Equalize
                        } else {
                            Op::Zoom
                        }
                    }
                    _ => Op::Park(rng.below(n) as usize),
                };
                match op {
                    Op::Split(k, axis) => {
                        let at = panes[k];
                        let r = l.apply(
                            &Intent::Split {
                                pane: wp(at),
                                axis: wire_axis(axis),
                                launch: Launch::default(),
                            },
                            &c,
                        );
                        match r {
                            Ok(fx) => local
                                .split(at, axis, spawned(&fx), bounds, &CELL_PARAMS)
                                .unwrap(),
                            Err(_) => {
                                let mut probe = local.clone();
                                assert_eq!(
                                    probe.split(at, axis, PaneId(u64::MAX), bounds, &CELL_PARAMS),
                                    Err(TreeError::TooSmall),
                                    "seed {seed} step {step}"
                                );
                            }
                        }
                    }
                    Op::Close(k) => {
                        if local.is_single() {
                            continue;
                        }
                        l.apply(
                            &Intent::ClosePane {
                                pane: wp(panes[k]),
                                confirmed: true,
                            },
                            &c,
                        )
                        .unwrap();
                        local.remove(panes[k]).unwrap();
                    }
                    Op::Focus(k) => {
                        l.apply(&Intent::FocusPane { pane: wp(panes[k]) }, &c)
                            .unwrap();
                        local.focus(panes[k]).unwrap();
                    }
                    Op::Dir(d) => {
                        l.apply(&Intent::FocusDirection { dir: wire_dir(d) }, &c)
                            .unwrap();
                        let layout = local.layout_all(bounds, &CELL_PARAMS);
                        local.focus_direction(d, &layout);
                    }
                    Op::Cycle(f) => {
                        l.apply(&Intent::CyclePane { forward: f }, &c).unwrap();
                        local.focus_cycle(f);
                    }
                    Op::Resize(d) => {
                        l.apply(&Intent::ResizePane { dir: wire_dir(d) }, &c)
                            .unwrap();
                        local.resize(d, 1, bounds, &CELL_PARAMS).unwrap();
                    }
                    Op::Drag(pos) => {
                        if local.is_single() {
                            continue;
                        }
                        l.apply(
                            &Intent::DragDivider {
                                tab: wt(tab),
                                path: vec![],
                                pos,
                            },
                            &c,
                        )
                        .unwrap();
                        local
                            .drag_divider(&SplitPath(vec![]), u32::from(pos), bounds, &CELL_PARAMS)
                            .unwrap();
                    }
                    Op::Equalize => {
                        l.apply(&Intent::Equalize { tab: wt(tab) }, &c).unwrap();
                        local.equalize();
                    }
                    Op::Zoom => {
                        l.apply(&Intent::ToggleZoom { tab: wt(tab) }, &c).unwrap();
                        local.toggle_zoom();
                    }
                    Op::Park(k) => {
                        if l.tray().len() >= MAX_PARKED {
                            continue;
                        }
                        let fx = l
                            .apply(
                                &Intent::Park {
                                    pane: wp(panes[k]),
                                    reason: ParkReason::User,
                                },
                                &c,
                            )
                            .unwrap();
                        local.replace(panes[k], spawned(&fx)).unwrap();
                    }
                }
                let t = l.tabs()[0].tree();
                let at = format!("seed {seed} step {step} {op:?}");
                assert_eq!(t.root(), local.root(), "{at}");
                assert_eq!(t.focused(), local.focused(), "{at}");
                assert_eq!(t.zoomed(), local.zoomed(), "{at}");
                assert_eq!(t.panes(), local.panes(), "{at}");
                let theirs: Vec<(PaneId, CellRect)> = local
                    .layout(bounds, &CELL_PARAMS)
                    .panes
                    .into_iter()
                    .map(|(p, r)| (p, CellRect::from_rect(r)))
                    .collect();
                assert_eq!(l.cell_layout(cols, rows), theirs, "{at}");
                // The document round trip restores the exact state, so a
                // reattach continues identically.
                if step.is_multiple_of(25) {
                    round_trip(&l);
                }
            }
        }
    }
}
