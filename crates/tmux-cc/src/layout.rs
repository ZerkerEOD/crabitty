//! tmux window layouts (the `window_layout` format variable and the
//! layout argument of `%layout-change`) and their conversion to our split
//! tree (spec 11.2).
//!
//! The grammar handled here, as tmux prints it (unverified against a real
//! tmux; written from published examples of the format):
//!
//! ```text
//! layout    = checksum "," cell
//! checksum  = 4 hex digits
//! cell      = W "x" H "," X "," Y ( "," PANE-ID | "{" cells "}" | "[" cells "]" )
//! cells     = cell ( "," cell )*
//! ```
//!
//! `{…}` lays children out left to right, `[…]` top to bottom; siblings are
//! separated by a one-cell border. The checksum is read and kept but not
//! verified: its algorithm is not in tmux's manual, and this client never
//! sends a custom layout back (it uses named layouts only, spec 11.3).

/// Longest layout string accepted (bytes).
pub const MAX_LAYOUT_LEN: usize = 64 << 10;

/// Deepest nesting of containers accepted.
pub const MAX_LAYOUT_DEPTH: usize = 32;

/// Most panes in one layout.
pub const MAX_LAYOUT_PANES: usize = 1024;

/// Largest window side tmux accepts (cells); larger is malformed.
pub const MAX_SIDE: u16 = 10_000;

/// Why a layout string was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutParseError {
    /// Malformed or inconsistent sizes.
    Malformed(&'static str),
    /// Well-formed, but our split tree cannot reproduce it exactly.
    Unrepresentable(&'static str),
    /// Not implemented by this build (WP-0 skeleton; no longer produced).
    Unsupported,
}

impl std::fmt::Display for LayoutParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "malformed tmux layout: {why}"),
            Self::Unrepresentable(why) => write!(f, "tmux layout not representable: {why}"),
            Self::Unsupported => f.write_str("not implemented"),
        }
    }
}

impl std::error::Error for LayoutParseError {}

/// One cell of a tmux layout, as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// Width in cells.
    pub cols: u16,
    /// Height in cells.
    pub rows: u16,
    /// Left column.
    pub x: u16,
    /// Top row.
    pub y: u16,
    /// Pane or container.
    pub kind: CellKind,
}

/// What a [`Cell`] holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellKind {
    /// A pane (tmux id without the `%`).
    Pane(u32),
    /// Children left to right (`{…}`).
    Row(Vec<Cell>),
    /// Children top to bottom (`[…]`).
    Column(Vec<Cell>),
}

/// A parsed layout string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The checksum tmux printed (not verified; see the module comment).
    pub checksum: u16,
    /// The root cell (the whole window).
    pub root: Cell,
}

/// Something about a layout our split tree shows differently from tmux.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unrepresentable {
    /// The pane is smaller than our minimum pane (`core::layout::MIN_CELLS`,
    /// passed in): our layout would draw it larger than its grid.
    BelowMinimum {
        /// tmux pane id.
        pane: u32,
    },
}

impl Layout {
    /// Parses a layout string (bounded: [`MAX_LAYOUT_LEN`],
    /// [`MAX_LAYOUT_DEPTH`], [`MAX_LAYOUT_PANES`]).
    pub fn parse(s: &str) -> Result<Self, LayoutParseError> {
        if s.len() > MAX_LAYOUT_LEN {
            return Err(LayoutParseError::Malformed("layout too long"));
        }
        let b = s.as_bytes();
        if b.len() < 5 || b[4] != b',' {
            return Err(LayoutParseError::Malformed("no checksum"));
        }
        let mut checksum = 0u16;
        for &c in &b[..4] {
            let d = (c as char)
                .to_digit(16)
                .ok_or(LayoutParseError::Malformed("bad checksum"))?;
            checksum = checksum * 16 + d as u16;
        }
        let mut p = Parser {
            s: b,
            i: 5,
            panes: Vec::new(),
        };
        let root = p.cell(0)?;
        if p.i != b.len() {
            return Err(LayoutParseError::Malformed("trailing text"));
        }
        let mut ids = p.panes;
        ids.sort_unstable();
        if ids.windows(2).any(|w| w[0] == w[1]) {
            return Err(LayoutParseError::Malformed("pane appears twice"));
        }
        Ok(Self { checksum, root })
    }

    /// Every pane with its size, in layout order.
    pub fn panes(&self) -> Vec<(u32, u16, u16)> {
        fn walk(c: &Cell, out: &mut Vec<(u32, u16, u16)>) {
            match &c.kind {
                CellKind::Pane(id) => out.push((*id, c.cols, c.rows)),
                CellKind::Row(k) | CellKind::Column(k) => k.iter().for_each(|c| walk(c, out)),
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut out);
        out
    }

    /// What our split tree cannot show as tmux does, given our smallest
    /// pane `(cols, rows)`.
    pub fn unrepresentable(&self, min: (u16, u16)) -> Vec<Unrepresentable> {
        self.panes()
            .into_iter()
            .filter(|&(_, c, r)| c < min.0 || r < min.1)
            .map(|(pane, _, _)| Unrepresentable::BelowMinimum { pane })
            .collect()
    }

    /// Converts to a split tree: an n-ary row or column becomes
    /// right-nested binary splits whose ratios, laid out in cells with a
    /// one-cell divider (spec 5.3), reproduce tmux's cell sizes exactly.
    /// Refuses geometry our tree cannot reproduce: children that do not
    /// tile their parent with one-cell borders.
    pub fn to_tree(&self) -> Result<TreeSpec, LayoutParseError> {
        convert(&self.root)
    }
}

/// A split tree from a tmux layout (n-ary rows and columns become
/// right-nested binary splits whose ratios reproduce the cell sizes).
#[derive(Clone, Debug, PartialEq)]
pub enum TreeSpec {
    /// A pane.
    Pane {
        /// tmux pane id.
        id: u32,
        /// Width in cells.
        cols: u16,
        /// Height in cells.
        rows: u16,
    },
    /// Two children.
    Split {
        /// `true`: side by side; `false`: stacked.
        horizontal: bool,
        /// Share of the first child in `(0, 1)`: its extent divided by the
        /// parent's extent minus the one-cell divider.
        ratio: f32,
        /// Left or top.
        first: Box<TreeSpec>,
        /// Right or bottom.
        second: Box<TreeSpec>,
    },
}

/// Converts a tmux `window_layout` string ([`Layout::parse`] then
/// [`Layout::to_tree`]).
pub fn layout_to_tree(s: &str) -> Result<TreeSpec, LayoutParseError> {
    Layout::parse(s)?.to_tree()
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    panes: Vec<u32>,
}

impl Parser<'_> {
    fn num(&mut self) -> Result<u32, LayoutParseError> {
        let start = self.i;
        while self.i < self.s.len() && self.s[self.i].is_ascii_digit() && self.i - start < 10 {
            self.i += 1;
        }
        if self.i == start {
            return Err(LayoutParseError::Malformed("number expected"));
        }
        std::str::from_utf8(&self.s[start..self.i])
            .ok()
            .and_then(|t| t.parse().ok())
            .ok_or(LayoutParseError::Malformed("number too large"))
    }

    fn side(&mut self) -> Result<u16, LayoutParseError> {
        let v = self.num()?;
        u16::try_from(v)
            .ok()
            .filter(|&v| v <= MAX_SIDE)
            .ok_or(LayoutParseError::Malformed("size out of range"))
    }

    fn eat(&mut self, c: u8) -> Result<(), LayoutParseError> {
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            Ok(())
        } else {
            Err(LayoutParseError::Malformed("unexpected character"))
        }
    }

    fn cell(&mut self, depth: usize) -> Result<Cell, LayoutParseError> {
        if depth > MAX_LAYOUT_DEPTH {
            return Err(LayoutParseError::Malformed("layout too deep"));
        }
        let cols = self.side()?;
        self.eat(b'x')?;
        let rows = self.side()?;
        self.eat(b',')?;
        let x = self.side()?;
        self.eat(b',')?;
        let y = self.side()?;
        if cols == 0 || rows == 0 {
            return Err(LayoutParseError::Malformed("empty cell"));
        }
        let kind = match self.s.get(self.i) {
            Some(b',') => {
                self.i += 1;
                let id = self.num()?;
                if self.panes.len() >= MAX_LAYOUT_PANES {
                    return Err(LayoutParseError::Malformed("too many panes"));
                }
                self.panes.push(id);
                CellKind::Pane(id)
            }
            Some(&open @ (b'{' | b'[')) => {
                self.i += 1;
                let close = if open == b'{' { b'}' } else { b']' };
                let mut kids = vec![self.cell(depth + 1)?];
                while self.s.get(self.i) == Some(&b',') {
                    self.i += 1;
                    kids.push(self.cell(depth + 1)?);
                }
                self.eat(close)?;
                if open == b'{' {
                    CellKind::Row(kids)
                } else {
                    CellKind::Column(kids)
                }
            }
            _ => return Err(LayoutParseError::Malformed("pane id or container expected")),
        };
        Ok(Cell {
            cols,
            rows,
            x,
            y,
            kind,
        })
    }
}

fn convert(c: &Cell) -> Result<TreeSpec, LayoutParseError> {
    match &c.kind {
        CellKind::Pane(id) => Ok(TreeSpec::Pane {
            id: *id,
            cols: c.cols,
            rows: c.rows,
        }),
        CellKind::Row(kids) => container(c, kids, true),
        CellKind::Column(kids) => container(c, kids, false),
    }
}

fn container(parent: &Cell, kids: &[Cell], horizontal: bool) -> Result<TreeSpec, LayoutParseError> {
    let un = LayoutParseError::Unrepresentable;
    // Along the split axis: (start, extent); across it: (start, extent).
    let along = |c: &Cell| {
        if horizontal {
            (c.x, c.cols)
        } else {
            (c.y, c.rows)
        }
    };
    let across = |c: &Cell| {
        if horizontal {
            (c.y, c.rows)
        } else {
            (c.x, c.cols)
        }
    };
    let (pstart, plen) = along(parent);
    let mut pos = u32::from(pstart);
    for (i, k) in kids.iter().enumerate() {
        if across(k) != across(parent) {
            return Err(un("child does not span its parent"));
        }
        let (s, l) = along(k);
        if i > 0 {
            pos += 1; // the border
        }
        if u32::from(s) != pos {
            return Err(un("children are not separated by one-cell borders"));
        }
        pos += u32::from(l);
    }
    if pos != u32::from(pstart) + u32::from(plen) {
        return Err(un("children do not fill their parent"));
    }
    nest(kids, horizontal, plen)
}

/// Right-nested binary splits over `kids`, whose extents plus borders sum
/// to `len`.
fn nest(kids: &[Cell], horizontal: bool, len: u16) -> Result<TreeSpec, LayoutParseError> {
    let (first, rest) = kids
        .split_first()
        .ok_or(LayoutParseError::Malformed("empty container"))?;
    if rest.is_empty() {
        return convert(first);
    }
    let first_len = if horizontal { first.cols } else { first.rows };
    let avail = len - 1;
    let rest_len = avail - first_len;
    Ok(TreeSpec::Split {
        horizontal,
        ratio: (f64::from(first_len) / f64::from(avail)) as f32,
        first: Box::new(convert(first)?),
        second: Box::new(nest(rest, horizontal, rest_len)?),
    })
}
