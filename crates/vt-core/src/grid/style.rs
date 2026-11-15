//! Colours and renditions (SGR, ECMA-48 section 8.3.117; xterm ctlseqs
//! "Character Attributes"; ITU T.416 for the colon colour forms).
//!
//! Cells do not hold a [`Style`]; they hold a [`StyleId`] into the grid's
//! interned [`StyleTable`]. A style is therefore free to be large and clear.

/// A colour as stored in a style, before any palette lookup. 4 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    /// The default foreground or background (SGR 39 / 49 / 59).
    #[default]
    Default,
    /// An indexed colour: 0–15 from SGR 30–37, 40–47, 90–97, 100–107, and
    /// 0–255 from `38;5;n` / `48;5;n` / `58;5;n`.
    Palette(u8),
    /// A direct colour from `38;2;r;g;b` or `38:2::r:g:b`.
    Rgb(u8, u8, u8),
}

/// An RGB triple, for palette entries and resolved colours.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgb {
    /// Red.
    pub r: u8,
    /// Green.
    pub g: u8,
    /// Blue.
    pub b: u8,
}

impl Rgb {
    /// Builds a colour.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// Underline style (SGR 4, 21, 24 and the `4:n` sub-parameter form).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Underline {
    /// No underline.
    #[default]
    None,
    /// SGR 4 or `4:1`.
    Single,
    /// SGR 21 or `4:2`.
    Double,
    /// `4:3`.
    Curly,
    /// `4:4`.
    Dotted,
    /// `4:5`.
    Dashed,
}

/// Boolean character attributes set by SGR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct Attributes {
    /// SGR 1.
    pub bold: bool,
    /// SGR 2.
    pub faint: bool,
    /// SGR 3.
    pub italic: bool,
    /// SGR 5 or 6.
    pub blink: bool,
    /// SGR 7.
    pub inverse: bool,
    /// SGR 8.
    pub invisible: bool,
    /// SGR 9.
    pub strikethrough: bool,
    /// SGR 53.
    pub overline: bool,
}

impl Attributes {
    /// No attribute set.
    pub const NONE: Self = Self {
        bold: false,
        faint: false,
        italic: false,
        blink: false,
        inverse: false,
        invisible: false,
        strikethrough: false,
        overline: false,
    };
}

/// The rendition of a cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Style {
    /// Foreground colour.
    pub fg: Color,
    /// Background colour. For an erased cell this is the background that was
    /// current when it was erased (background colour erase, as xterm does).
    pub bg: Color,
    /// Underline colour (SGR 58); `Default` means "same as foreground".
    pub underline_color: Color,
    /// Boolean attributes.
    pub attributes: Attributes,
    /// Underline style.
    pub underline: Underline,
}

impl Style {
    /// The default rendition (SGR 0). Always [`StyleId::DEFAULT`].
    pub const DEFAULT: Self = Self {
        fg: Color::Default,
        bg: Color::Default,
        underline_color: Color::Default,
        attributes: Attributes::NONE,
        underline: Underline::None,
    };
}

impl Default for Style {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Index of an interned [`Style`] in a grid's [`StyleTable`].
///
/// Ids are scoped to one grid (primary or alternate) and to its lifetime;
/// they are not stable across a style garbage collection, which rewrites every
/// cell that refers to a moved entry. Snapshots re-index styles into their own
/// table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StyleId(pub u32);

impl StyleId {
    /// The default style. Entry 0 of every table, never collected.
    pub const DEFAULT: Self = Self(0);
}

/// The interned styles of one grid.
///
/// Interning uses a deterministic hash (no `RandomState`), so ids depend only
/// on the byte stream. When the table exceeds twice its size after the last
/// collection (minimum 4096 entries), a mark-and-sweep pass over the grid's
/// rows drops unreferenced entries and renumbers. Live entries can never
/// exceed the number of cells in the grid plus one, which the scrollback caps
/// bound.
#[derive(Clone, Debug)]
pub struct StyleTable {
    styles: Vec<Style>,
}

impl Default for StyleTable {
    fn default() -> Self {
        Self {
            styles: vec![Style::DEFAULT],
        }
    }
}

impl StyleTable {
    /// The style for `id`. An unknown id reads as the default style.
    pub fn get(&self, id: StyleId) -> &Style {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| self.styles.get(i))
            .unwrap_or(&Style::DEFAULT)
    }

    /// Number of entries, the default included.
    pub fn len(&self) -> usize {
        self.styles.len()
    }

    /// Always false: entry 0 exists.
    pub fn is_empty(&self) -> bool {
        self.styles.is_empty()
    }
}

/// The xterm default 256-colour palette: the 16 system colours from xterm's
/// documented defaults, the 6×6×6 cube with levels 0, 95, 135, 175, 215, 255,
/// and the 24-step grey ramp `8 + 10 n` (xterm ctlseqs, "256-colour" notes;
/// the embedder normally replaces it with its theme).
pub fn xterm_palette() -> [Rgb; 256] {
    const SYSTEM: [(u8, u8, u8); 16] = [
        (0x00, 0x00, 0x00),
        (0xcd, 0x00, 0x00),
        (0x00, 0xcd, 0x00),
        (0xcd, 0xcd, 0x00),
        (0x00, 0x00, 0xee),
        (0xcd, 0x00, 0xcd),
        (0x00, 0xcd, 0xcd),
        (0xe5, 0xe5, 0xe5),
        (0x7f, 0x7f, 0x7f),
        (0xff, 0x00, 0x00),
        (0x00, 0xff, 0x00),
        (0xff, 0xff, 0x00),
        (0x5c, 0x5c, 0xff),
        (0xff, 0x00, 0xff),
        (0x00, 0xff, 0xff),
        (0xff, 0xff, 0xff),
    ];
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let mut p = [Rgb::default(); 256];
    for (i, (r, g, b)) in SYSTEM.iter().enumerate() {
        p[i] = Rgb::new(*r, *g, *b);
    }
    for i in 0..216 {
        p[16 + i] = Rgb::new(LEVELS[i / 36], LEVELS[(i / 6) % 6], LEVELS[i % 6]);
    }
    for i in 0..24 {
        let v = 8 + 10 * i as u8;
        p[232 + i] = Rgb::new(v, v, v);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_palette() {
        assert_eq!(std::mem::size_of::<Color>(), 4);
        let p = xterm_palette();
        assert_eq!(p[16], Rgb::new(0, 0, 0));
        assert_eq!(p[231], Rgb::new(255, 255, 255));
        assert_eq!(p[255], Rgb::new(238, 238, 238));
        let t = StyleTable::default();
        assert_eq!(*t.get(StyleId(77)), Style::DEFAULT);
    }
}
