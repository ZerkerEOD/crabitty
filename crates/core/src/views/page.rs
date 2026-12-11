//! The window of loaded blocks of one timeline in a view tab
//! (`docs/specs/plugins.md` 22.5).
//!
//! A timeline can be far longer than a tab holds, so the tab keeps a window
//! of at most [`MAX_BLOCKS`] blocks (and [`MAX_ROWS`] rows, [`MAX_BYTES`]
//! bytes), each with its replayed bytes and the rows it takes at the
//! display width. Rows are counted from 0 at the first row of the first
//! loaded block: the window feeds a fresh display pane (or one cleared with
//! its cursor at column 0) and adds that row's id.
//!
//! The anchor is the block at the top of the screen and how many of its
//! rows are above the top. When blocks come in front (a terminal can only
//! append), the display pane is rebuilt from the cached bytes and scrolled
//! so the anchor keeps its screen row.
//!
//! Replaying a page is the heavy step ([`prepare_page`]); it is separate
//! from [`PageWindow::merge_prepared`] so the window can run it off the UI
//! thread.

use std::collections::VecDeque;
use std::ops::Range;

use super::replay::{self, ReplayLimits};
use super::{Block, Body, Direction, Page, ViewCuts, ViewRequest, clamp_page};
use crate::shown_time::ShownZone;

/// Blocks a tab holds at most.
pub const MAX_BLOCKS: usize = 200;
/// Rows a tab holds at most (the display pane's scrollback must hold this
/// many and a screen more).
pub const MAX_ROWS: usize = 20_000;
/// Replayed bytes a tab holds at most.
pub const MAX_BYTES: usize = 32 << 20;
/// Blocks asked for at a time.
pub const ASK_BLOCKS: u32 = 50;
/// How close to the first or last loaded row the screen may come before
/// more blocks are asked for.
pub const EDGE_ROWS: usize = 100;

/// One loaded block: its header data (the body left out), its replayed
/// body, and its rows at the current width.
#[derive(Clone, Debug)]
struct Loaded {
    head: Block,
    body: Vec<u8>,
    header: Vec<u8>,
    header_rows: usize,
    rows: usize,
}

impl Loaded {
    fn new(mut b: Block, zone: &ShownZone, width: u16, limits: &ReplayLimits) -> Self {
        let body = replay::replay_body(&b.body, limits);
        b.body = Body::Missing(String::new());
        let mut l = Self {
            head: b,
            body,
            header: Vec::new(),
            header_rows: 0,
            rows: 0,
        };
        l.layout(zone, width);
        l
    }

    /// Header and row counts for `width`; the body is not parsed again.
    fn layout(&mut self, zone: &ShownZone, width: u16) {
        self.header = replay::block_header(&self.head, zone, width);
        let mut m = replay::Measure::new(width);
        let mut first = self.header.clone();
        first.extend_from_slice(b"\r\n");
        self.header_rows = m.feed(&first);
        self.rows = m.feed(&self.body);
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&replay::frame_block(
            &self.header,
            &self.body,
            self.head.exit,
        ));
    }

    fn size(&self) -> usize {
        self.header.len() + self.body.len() + 48
    }
}

/// A page replayed and measured, ready for [`PageWindow::merge_prepared`].
#[derive(Clone, Debug)]
pub struct PreparedPage {
    direction: Direction,
    width: u16,
    title: String,
    blocks: Vec<Loaded>,
    older: bool,
    newer: bool,
    note: Option<String>,
    pending: bool,
    cuts: ViewCuts,
}

/// Clamps `page` ([`clamp_page`]), replays each block's body and measures
/// it at `width`: the heavy step of a merge, plain and `Send`.
#[must_use]
pub fn prepare_page(
    page: Page,
    direction: Direction,
    zone: &ShownZone,
    width: u16,
) -> PreparedPage {
    let (page, cuts) = clamp_page(page, direction);
    let limits = ReplayLimits::default();
    PreparedPage {
        direction,
        width,
        title: page.title,
        blocks: page
            .blocks
            .into_iter()
            .map(|b| Loaded::new(b, zone, width, &limits))
            .collect(),
        older: page.older,
        newer: page.newer,
        note: page.note,
        pending: page.pending,
        cuts,
    }
}

/// How the display pane changes after a merge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rebuild {
    /// Nothing changed.
    Nothing,
    /// Feed these bytes at the end of the display pane.
    Append(Vec<u8>),
    /// Throw the display pane's content away and feed `bytes`; then put
    /// row `top_row` at the top of the screen (`None`: show the end).
    Replace {
        /// The whole content.
        bytes: Vec<u8>,
        /// The row to put at the top of the screen.
        top_row: Option<usize>,
    },
}

/// The block at the top of the screen and how many of its rows are above
/// the top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    /// The block's id.
    pub block: String,
    /// Its rows above the top of the screen.
    pub offset: usize,
}

/// Where one loaded block is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRows {
    /// Its first row (its header).
    pub start: usize,
    /// Rows of its header.
    pub header: usize,
    /// All its rows.
    pub rows: usize,
}

/// The loaded blocks of one timeline in a tab.
#[derive(Clone, Debug)]
pub struct PageWindow {
    source: String,
    title: String,
    zone: ShownZone,
    width: u16,
    blocks: VecDeque<Loaded>,
    older: bool,
    newer: bool,
    note: Option<String>,
    pending: bool,
    cuts: ViewCuts,
    anchor: Option<Anchor>,
    asking: Option<Direction>,
    replace_next: bool,
    max_blocks: usize,
    max_rows: usize,
    max_bytes: usize,
}

impl PageWindow {
    /// An empty window for `source`, shown `width` columns wide.
    #[must_use]
    pub fn new(source: String, zone: ShownZone, width: u16) -> Self {
        Self {
            source,
            title: String::new(),
            zone,
            width: width.max(1),
            blocks: VecDeque::new(),
            older: false,
            newer: false,
            note: None,
            pending: false,
            cuts: ViewCuts::default(),
            anchor: None,
            asking: None,
            replace_next: false,
            max_blocks: MAX_BLOCKS,
            max_rows: MAX_ROWS,
            max_bytes: MAX_BYTES,
        }
    }

    /// The same with other limits (tests).
    #[must_use]
    pub fn with_limits(mut self, blocks: usize, rows: usize, bytes: usize) -> Self {
        self.max_blocks = blocks.max(1);
        self.max_rows = rows.max(1);
        self.max_bytes = bytes.max(1);
        self
    }

    /// The first request: the page around `block`, or the newest blocks.
    /// Its answer replaces whatever is loaded.
    pub fn first_request(&mut self, block: Option<String>) -> ViewRequest {
        self.anchor = block.clone().map(|block| Anchor { block, offset: 0 });
        self.ask_replace()
    }

    /// The anchor stays; everything is asked again (`views.invalidate`).
    pub fn invalidate(&mut self) -> ViewRequest {
        self.ask_replace()
    }

    fn ask_replace(&mut self) -> ViewRequest {
        self.replace_next = true;
        let anchor = self.anchor.as_ref().map(|a| a.block.clone());
        let direction = if anchor.is_some() {
            Direction::Around
        } else {
            Direction::Older
        };
        self.asking = Some(direction);
        ViewRequest::Timeline {
            source: self.source.clone(),
            anchor,
            direction,
            max: ASK_BLOCKS,
        }
    }

    /// The screen shows rows `top_row..=bottom_row`: the anchor follows,
    /// and older (or newer) blocks are asked for when the screen comes
    /// within [`EDGE_ROWS`] of the first (or last) loaded row and the page
    /// said there are more. One request at a time.
    pub fn request_for_scroll(&mut self, top_row: usize, bottom_row: usize) -> Option<ViewRequest> {
        if let Some((i, start)) = self.block_at(top_row) {
            self.anchor = Some(Anchor {
                block: self.blocks[i].head.id.clone(),
                offset: top_row - start,
            });
        }
        if self.asking.is_some() || self.blocks.is_empty() {
            return None;
        }
        let (direction, anchor) = if top_row < EDGE_ROWS && self.older {
            (Direction::Older, self.blocks.front())
        } else if bottom_row.saturating_add(EDGE_ROWS) >= self.total_rows() && self.newer {
            (Direction::Newer, self.blocks.back())
        } else {
            return None;
        };
        let anchor = anchor.map(|b| b.head.id.clone());
        self.asking = Some(direction);
        Some(ViewRequest::Timeline {
            source: self.source.clone(),
            anchor,
            direction,
            max: ASK_BLOCKS,
        })
    }

    /// A request failed (or was given up): another may be made.
    pub fn failed(&mut self) {
        self.asking = None;
        self.replace_next = false;
    }

    /// Merges a page answered for `direction` (clamped and replayed here:
    /// heavy; see [`prepare_page`] and [`PageWindow::merge_prepared`]).
    pub fn merge(&mut self, page: Page, direction: Direction) -> Rebuild {
        let p = prepare_page(page, direction, &self.zone, self.width);
        self.merge_prepared(p)
    }

    /// Merges a prepared page. An answer to the first request, to
    /// [`PageWindow::invalidate`] or for [`Direction::Around`] replaces what
    /// is loaded; older blocks go in front (the pane is rebuilt and the
    /// anchor keeps its row); newer blocks are appended, unless blocks had
    /// to be dropped in front to stay within the limits. Blocks already
    /// loaded are not loaded twice. A replacing page that holds nothing and
    /// says that more is coming (the source is still being read) leaves
    /// what is loaded: the answer after it replaces.
    pub fn merge_prepared(&mut self, mut p: PreparedPage) -> Rebuild {
        self.asking = None;
        let replace = std::mem::take(&mut self.replace_next) || p.direction == Direction::Around;
        if replace && p.pending && p.blocks.is_empty() && !self.blocks.is_empty() {
            self.pending = true;
            return Rebuild::Nothing;
        }
        if p.width != self.width {
            for b in &mut p.blocks {
                b.layout(&self.zone, self.width);
            }
        }
        if !p.title.is_empty() {
            self.title = p.title;
        }
        self.note = p.note;
        self.pending = p.pending;
        self.cuts = p.cuts;
        if replace {
            self.blocks = p.blocks.into();
            self.older = p.older;
            self.newer = p.newer;
            self.trim_around();
            return self.full();
        }
        p.blocks
            .retain(|b| !self.blocks.iter().any(|l| l.head.id == b.head.id));
        match p.direction {
            Direction::Older => {
                if p.blocks.is_empty() {
                    self.older = false;
                    return Rebuild::Nothing;
                }
                self.older = p.older;
                for b in p.blocks.into_iter().rev() {
                    self.blocks.push_front(b);
                }
                while self.over() {
                    self.blocks.pop_back();
                    self.newer = true;
                }
                self.full()
            }
            Direction::Newer | Direction::Around => {
                if p.blocks.is_empty() {
                    self.newer = false;
                    return Rebuild::Nothing;
                }
                self.newer = p.newer;
                let mut bytes = Vec::new();
                for b in &p.blocks {
                    b.write(&mut bytes);
                }
                self.blocks.extend(p.blocks);
                let mut dropped = false;
                while self.over() {
                    self.blocks.pop_front();
                    self.older = true;
                    dropped = true;
                }
                if dropped {
                    self.full()
                } else {
                    Rebuild::Append(bytes)
                }
            }
        }
    }

    /// The window holds more than its limits (and more than one block).
    fn over(&self) -> bool {
        self.blocks.len() > 1
            && (self.blocks.len() > self.max_blocks
                || self.total_rows() > self.max_rows
                || self.blocks.iter().map(Loaded::size).sum::<usize>() > self.max_bytes)
    }

    /// After a replacing merge: drops blocks from the side farther from the
    /// anchor until within the limits.
    fn trim_around(&mut self) {
        while self.over() {
            let at = self
                .anchor
                .as_ref()
                .and_then(|a| self.blocks.iter().position(|b| b.head.id == a.block))
                .unwrap_or(self.blocks.len());
            if at * 2 >= self.blocks.len() {
                self.blocks.pop_front();
                self.older = true;
            } else {
                self.blocks.pop_back();
                self.newer = true;
            }
        }
    }

    /// The whole content and the row to put at the top so the anchor keeps
    /// its screen row (`None`: the end, when there is no anchor or its
    /// block is gone).
    #[must_use]
    pub fn full(&self) -> Rebuild {
        let mut bytes = Vec::with_capacity(self.blocks.iter().map(Loaded::size).sum());
        for b in &self.blocks {
            b.write(&mut bytes);
        }
        Rebuild::Replace {
            bytes,
            top_row: self.anchor_row(),
        }
    }

    /// The row the anchor puts at the top of the screen.
    #[must_use]
    pub fn anchor_row(&self) -> Option<usize> {
        let a = self.anchor.as_ref()?;
        let r = self.block_rows(&a.block)?;
        Some(r.start + a.offset.min(r.rows.saturating_sub(1)))
    }

    /// A new display width: headers and row counts again (stored output is
    /// not parsed again), and the pane rebuilt.
    pub fn set_width(&mut self, width: u16) -> Rebuild {
        let width = width.max(1);
        if width == self.width {
            return Rebuild::Nothing;
        }
        self.width = width;
        for b in &mut self.blocks {
            b.layout(&self.zone, width);
        }
        self.full()
    }

    /// The display width the rows are counted at.
    #[must_use]
    pub fn width(&self) -> u16 {
        self.width
    }

    /// The zone times are shown in.
    #[must_use]
    pub fn zone(&self) -> &ShownZone {
        &self.zone
    }

    /// The source.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The source's title from the last page (empty before one came).
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The last page's note.
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// The last page said more will come.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// What the last page's clamp cut.
    #[must_use]
    pub fn cuts(&self) -> ViewCuts {
        self.cuts
    }

    /// There are older blocks than the loaded ones.
    #[must_use]
    pub fn older(&self) -> bool {
        self.older
    }

    /// There are newer blocks than the loaded ones.
    #[must_use]
    pub fn newer(&self) -> bool {
        self.newer
    }

    /// A request is outstanding.
    #[must_use]
    pub fn is_asking(&self) -> bool {
        self.asking.is_some()
    }

    /// The anchor.
    #[must_use]
    pub fn anchor(&self) -> Option<&Anchor> {
        self.anchor.as_ref()
    }

    /// Loaded blocks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// No block is loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The loaded blocks' ids, oldest first.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.blocks.iter().map(|b| b.head.id.as_str())
    }

    /// A loaded block's header data (its body is not kept).
    #[must_use]
    pub fn block(&self, id: &str) -> Option<&Block> {
        self.blocks
            .iter()
            .find(|b| b.head.id == id)
            .map(|b| &b.head)
    }

    /// The index of a loaded block.
    #[must_use]
    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.blocks.iter().position(|b| b.head.id == id)
    }

    /// The id of the loaded block at `index`.
    #[must_use]
    pub fn id_at(&self, index: usize) -> Option<&str> {
        self.blocks.get(index).map(|b| b.head.id.as_str())
    }

    /// Where a loaded block is.
    #[must_use]
    pub fn block_rows(&self, id: &str) -> Option<BlockRows> {
        let mut start = 0usize;
        for b in &self.blocks {
            if b.head.id == id {
                return Some(BlockRows {
                    start,
                    header: b.header_rows,
                    rows: b.rows,
                });
            }
            start += b.rows;
        }
        None
    }

    /// The rows of every loaded block, oldest first.
    #[must_use]
    pub fn rows(&self) -> Vec<Range<usize>> {
        let mut start = 0usize;
        self.blocks
            .iter()
            .map(|b| {
                let r = start..start + b.rows;
                start += b.rows;
                r
            })
            .collect()
    }

    /// All loaded rows.
    #[must_use]
    pub fn total_rows(&self) -> usize {
        self.blocks.iter().map(|b| b.rows).sum()
    }

    /// The block holding `row` and its first row; the last block for a row
    /// past the end.
    fn block_at(&self, row: usize) -> Option<(usize, usize)> {
        let mut start = 0usize;
        for (i, b) in self.blocks.iter().enumerate() {
            if row < start + b.rows || i + 1 == self.blocks.len() {
                return Some((i, start));
            }
            start += b.rows;
        }
        None
    }
}
