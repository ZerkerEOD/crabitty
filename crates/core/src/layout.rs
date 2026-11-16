//! Tabs of split panes: identifiers and the split tree
//! (`docs/specs/daily-driver.md` section 3; ADR 0126).
//!
//! The core owns layout. A window holds tabs; a tab holds a binary tree
//! whose leaves are panes and whose inner nodes split their rectangle
//! horizontally or vertically at a ratio. [`SplitTree::layout`] turns the
//! tree into pane rectangles and divider rectangles in physical pixels;
//! the renderer draws them and the shells never see the tree.
//!
//! **Skeleton status.** Identifiers, the tree type and its operations are
//! fixed. [`SplitTree::single`], [`SplitTree::panes`] and the one-pane case
//! of [`SplitTree::layout`] work (that is all Phase 2 needs); the other
//! operations return [`LayoutError::NotImplemented`] until work package
//! WP-W implements them with the rules of spec section 3.

/// A pane, unique within the process for its lifetime (never reused).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PaneId(pub u64);

/// A tab, unique within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabId(pub u64);

/// A native window, unique within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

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

/// The result of [`SplitTree::layout`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// Every visible pane and its rectangle, in tree order.
    pub panes: Vec<(PaneId, Rect)>,
    /// Divider rectangles, with the path of the split they belong to (for
    /// mouse dragging).
    pub dividers: Vec<(SplitPath, Rect)>,
}

/// Addresses an inner node: the child choices from the root (`false` =
/// first, `true` = second).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SplitPath(pub Vec<bool>);

/// Why a layout operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// The pane is not in this tree.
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

impl SplitTree {
    /// A tab with one pane.
    pub fn single(pane: PaneId) -> Self {
        Self {
            root: Node::Leaf(pane),
            focused: pane,
            zoomed: None,
        }
    }

    /// The root node.
    pub fn root(&self) -> &Node {
        &self.root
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
        fn walk(n: &Node, out: &mut Vec<PaneId>) {
            match n {
                Node::Leaf(p) => out.push(*p),
                Node::Split { first, second, .. } => {
                    walk(first, out);
                    walk(second, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut out);
        out
    }

    /// Splits `at` and puts `new` in the second half (right of or below
    /// `at`); `new` becomes focused; zoom ends. `bounds` is the tab's
    /// rectangle, used for the minimum-size check.
    ///
    /// Skeleton: [`LayoutError::NotImplemented`].
    pub fn split(
        &mut self,
        at: PaneId,
        axis: Axis,
        new: PaneId,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), LayoutError> {
        let _ = (at, axis, new, bounds, params);
        Err(LayoutError::NotImplemented)
    }

    /// Removes `pane`; its sibling takes the parent's place; focus moves to
    /// the pane that was most recently focused among the remaining, else
    /// the sibling's first leaf.
    ///
    /// Skeleton: [`LayoutError::NotImplemented`] (or `LastPane`).
    pub fn remove(&mut self, pane: PaneId) -> Result<(), LayoutError> {
        if self.root == Node::Leaf(pane) {
            return Err(LayoutError::LastPane);
        }
        Err(LayoutError::NotImplemented)
    }

    /// Moves focus to the nearest pane in `dir` from the focused one
    /// (spec section 3.2: overlapping edge first, then most recently
    /// focused). Returns the newly focused pane, or `None` at an edge.
    ///
    /// Skeleton: `None`.
    pub fn focus_direction(&mut self, dir: Direction, layout: &Layout) -> Option<PaneId> {
        let _ = (dir, layout);
        None
    }

    /// Focuses `pane`.
    pub fn focus(&mut self, pane: PaneId) -> Result<(), LayoutError> {
        if self.panes().contains(&pane) {
            self.focused = pane;
            Ok(())
        } else {
            Err(LayoutError::NoSuchPane(pane))
        }
    }

    /// Moves the nearest divider on the focused pane's `dir` side by
    /// `cells` cells (negative shrinks).
    ///
    /// Skeleton: [`LayoutError::NotImplemented`].
    pub fn resize(
        &mut self,
        dir: Direction,
        cells: i32,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), LayoutError> {
        let _ = (dir, cells, bounds, params);
        Err(LayoutError::NotImplemented)
    }

    /// Sets the ratio of the split at `path` from a divider drag to pixel
    /// position `pos` along its axis.
    ///
    /// Skeleton: [`LayoutError::NotImplemented`].
    pub fn drag_divider(
        &mut self,
        path: &SplitPath,
        pos: u32,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<(), LayoutError> {
        let _ = (path, pos, bounds, params);
        Err(LayoutError::NotImplemented)
    }

    /// Every split back to an even share.
    ///
    /// Skeleton: no effect.
    pub fn equalize(&mut self) {}

    /// Zooms the focused pane, or ends the zoom.
    pub fn toggle_zoom(&mut self) {
        self.zoomed = match self.zoomed {
            Some(_) => None,
            None if matches!(self.root, Node::Leaf(_)) => None,
            None => Some(self.focused),
        };
    }

    /// Pane and divider rectangles inside `bounds`.
    ///
    /// Skeleton: a single pane fills `bounds`; a split tree yields the
    /// focused pane only.
    pub fn layout(&self, bounds: Rect, params: &LayoutParams) -> Layout {
        let _ = params;
        let pane = match (&self.root, self.zoomed) {
            (Node::Leaf(p), _) => *p,
            (_, Some(z)) => z,
            _ => self.focused,
        };
        Layout {
            panes: vec![(pane, bounds)],
            dividers: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_pane_fills_the_tab() {
        let t = SplitTree::single(PaneId(1));
        let params = LayoutParams {
            divider: 1,
            cell: (10, 20),
            min_cells: (2, 1),
        };
        let l = t.layout([0, 30, 800, 570], &params);
        assert_eq!(l.panes, [(PaneId(1), [0, 30, 800, 570])]);
        assert!(l.dividers.is_empty());
        assert_eq!(t.panes(), [PaneId(1)]);
        let mut t = t;
        t.toggle_zoom();
        assert_eq!(t.zoomed(), None, "a lone pane does not zoom");
        assert_eq!(t.clone().remove(PaneId(1)), Err(LayoutError::LastPane));
    }
}
