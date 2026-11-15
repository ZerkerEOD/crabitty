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
/// Ids are scoped to one grid (primary or alternate) and to its lifetime. A
/// style garbage collection never renumbers a live id, but it frees ids no
/// cell uses and recycles them later, so an id held outside the grid is valid
/// only while the table's generation is unchanged ([`StyleTable`]). Snapshots
/// re-index styles into their own table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StyleId(pub u32);

impl StyleId {
    /// The default style. Entry 0 of every table, never collected.
    pub const DEFAULT: Self = Self(0);
}

/// The interned styles of one grid.
///
/// Interning uses a deterministic hash (a fixed 14-byte encoding mixed
/// with the SplitMix64 finaliser, no `RandomState`), so ids depend only on the byte stream. When the number of
/// live entries exceeds twice the number left by the last collection (minimum
/// 4096), the grid runs a mark-and-sweep pass over its rows and frees every
/// entry no cell refers to.
///
/// Ids of live entries never change: freed ids are recycled (lowest first),
/// so a collection never has to rewrite cells. The few most recently interned
/// ids are kept alive as roots, so an id the executor has just cached for its
/// pen survives a collection triggered by the next intern. Live entries can
/// never exceed the number of cells in the grid plus the roots, which the
/// scrollback caps bound.
#[derive(Clone, Debug)]
pub struct StyleTable {
    /// Slot `i` holds the style of id `i`; `None` is a free slot.
    slots: Vec<Option<Style>>,
    /// Free ids, highest first (so `pop` recycles the lowest).
    free: Vec<u32>,
    /// Open-addressing index: `id + 1` per slot, 0 for empty. Length is a
    /// power of two at least twice the live count.
    index: Vec<u32>,
    live: usize,
    /// Live count at which the next intern collects first.
    threshold: usize,
    /// Recently interned ids, kept alive by collections.
    recent: [StyleId; RECENT_ROOTS],
    recent_next: usize,
    /// Incremented whenever an id may stop meaning the style it was handed
    /// out for (a collection frees entries; their ids are recycled). An id
    /// obtained while the generation was `g` is live and unchanged as long
    /// as the generation is still `g`. Derived state: never saved.
    generation: u64,
}

/// Number of recently interned ids treated as roots by a collection.
const RECENT_ROOTS: usize = 4;
/// Minimum collection threshold (spec "Styles").
pub(crate) const STYLE_GC_MIN: usize = 4096;

impl Default for StyleTable {
    fn default() -> Self {
        let mut t = Self {
            slots: vec![Some(Style::DEFAULT)],
            free: Vec::new(),
            index: vec![0; 8],
            live: 1,
            threshold: STYLE_GC_MIN,
            recent: [StyleId::DEFAULT; RECENT_ROOTS],
            recent_next: 0,
            generation: 0,
        };
        t.index_insert(StyleId::DEFAULT);
        t
    }
}

impl StyleTable {
    /// The style for `id`. An unknown or freed id reads as the default style.
    pub fn get(&self, id: StyleId) -> &Style {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| self.slots.get(i))
            .and_then(Option::as_ref)
            .unwrap_or(&Style::DEFAULT)
    }

    /// Number of live entries, the default included.
    pub fn len(&self) -> usize {
        self.live
    }

    /// Always false: entry 0 exists.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Whether `id` refers to a live entry.
    pub fn contains(&self, id: StyleId) -> bool {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| self.slots.get(i))
            .is_some_and(Option::is_some)
    }

    /// A table holding exactly `styles`, entry `i` getting id `i`, for
    /// snapshot restore. `None` unless entry 0 is [`Style::DEFAULT`] and no
    /// style appears twice (a saved table never repeats one: interning looks
    /// a style up before inserting it).
    pub(crate) fn from_styles(styles: &[Style]) -> Option<Self> {
        let (first, rest) = styles.split_first()?;
        if *first != Style::DEFAULT {
            return None;
        }
        let mut t = Self::default();
        for s in rest {
            if t.lookup(s).is_some() {
                return None;
            }
            t.insert(*s);
        }
        t.threshold = (2 * t.live).max(STYLE_GC_MIN);
        Some(t)
    }

    /// The collection generation (see the field). Callers that cache an id
    /// re-validate it by comparing generations instead of styles.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Continues the generation sequence of a table this one replaces, so
    /// ids cached against the old table never validate against this one.
    pub(crate) fn follow_generation(&mut self, previous: u64) {
        self.generation = previous.wrapping_add(1);
    }

    /// Number of id slots (live plus free); ids are below this.
    pub(crate) fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// The id of an already interned style.
    pub(crate) fn lookup(&self, style: &Style) -> Option<StyleId> {
        let mask = self.index.len() - 1;
        let mut i = (hash_style(style) as usize) & mask;
        loop {
            let v = self.index[i];
            if v == 0 {
                return None;
            }
            let id = StyleId(v - 1);
            if self.slots.get((v - 1) as usize).and_then(Option::as_ref) == Some(style) {
                return Some(id);
            }
            i = (i + 1) & mask;
        }
    }

    /// Whether inserting a new style must be preceded by a collection.
    pub(crate) fn wants_collection(&self) -> bool {
        self.live >= self.threshold
    }

    /// Records `id` as recently used (a collection root).
    pub(crate) fn touch(&mut self, id: StyleId) {
        if self.recent.contains(&id) {
            return;
        }
        self.recent[self.recent_next] = id;
        self.recent_next = (self.recent_next + 1) % RECENT_ROOTS;
    }

    /// Inserts a style that is not in the table.
    pub(crate) fn insert(&mut self, style: Style) -> StyleId {
        let id = match self.free.pop() {
            Some(id) => {
                if let Some(slot) = self.slots.get_mut(id as usize) {
                    *slot = Some(style);
                }
                StyleId(id)
            }
            None => {
                // Live entries are bounded by cells + roots, far below u32.
                let id = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
                self.slots.push(Some(style));
                StyleId(id)
            }
        };
        self.live += 1;
        if self.live * 2 > self.index.len() {
            self.rebuild_index((self.live * 2).next_power_of_two().max(8) * 2);
        } else {
            self.index_insert(id);
        }
        id
    }

    /// Frees every entry whose `marked` bit is false (entry 0 and the recent
    /// roots are always kept), then sets the next threshold.
    pub(crate) fn sweep(&mut self, marked: &mut [bool]) {
        if let Some(m) = marked.get_mut(0) {
            *m = true;
        }
        for id in self.recent {
            if let Some(m) = marked.get_mut(id.0 as usize) {
                *m = true;
            }
        }
        self.generation = self.generation.wrapping_add(1);
        self.free.clear();
        self.live = 0;
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if marked.get(i).copied().unwrap_or(false) && slot.is_some() {
                self.live += 1;
            } else {
                *slot = None;
            }
        }
        // Drop trailing free slots so the table can shrink.
        while self.slots.len() > 1 && self.slots.last().is_some_and(Option::is_none) {
            self.slots.pop();
        }
        self.free = (0..self.slots.len())
            .rev()
            .filter(|&i| self.slots[i].is_none())
            .map(|i| i as u32)
            .collect();
        if self.slots.capacity() > 2 * self.slots.len().max(STYLE_GC_MIN) {
            self.slots.shrink_to(self.slots.len().max(STYLE_GC_MIN));
        }
        self.threshold = (2 * self.live).max(STYLE_GC_MIN);
        self.rebuild_index((self.live * 2).next_power_of_two().max(8) * 2);
    }

    /// Approximate heap bytes.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<Option<Style>>()
            + self.free.capacity() * 4
            + self.index.capacity() * 4
    }

    fn rebuild_index(&mut self, len: usize) {
        self.index.clear();
        self.index.resize(len, 0);
        for i in 0..self.slots.len() {
            if self.slots[i].is_some() {
                self.index_insert(StyleId(i as u32));
            }
        }
    }

    fn index_insert(&mut self, id: StyleId) {
        let Some(Some(style)) = self.slots.get(id.0 as usize) else {
            return;
        };
        let mask = self.index.len() - 1;
        let mut i = (hash_style(style) as usize) & mask;
        while self.index[i] != 0 {
            i = (i + 1) & mask;
        }
        self.index[i] = id.0 + 1;
    }
}

/// A deterministic 64-bit hash of `style` (the same on every platform; not
/// a security control, collisions only cost a probe). The style is packed
/// into 14 bytes (three colours as tag and three bytes, the attribute bits,
/// the underline style) held in two words, which are mixed with the
/// SplitMix64 finaliser (Steele, Lea and Flood, "Fast splittable
/// pseudorandom number generators", 2014) so the low bits the index uses
/// depend on every input bit.
fn hash_style(s: &Style) -> u64 {
    fn color(c: Color) -> u64 {
        match c {
            Color::Default => 0,
            Color::Palette(i) => 1 | u64::from(i) << 8,
            Color::Rgb(r, g, b) => 2 | u64::from(r) << 8 | u64::from(g) << 16 | u64::from(b) << 24,
        }
    }
    let a = s.attributes;
    let attrs = u64::from(a.bold)
        | u64::from(a.faint) << 1
        | u64::from(a.italic) << 2
        | u64::from(a.blink) << 3
        | u64::from(a.inverse) << 4
        | u64::from(a.invisible) << 5
        | u64::from(a.strikethrough) << 6
        | u64::from(a.overline) << 7;
    let lo = color(s.fg) | color(s.bg) << 32;
    let hi = color(s.underline_color) | attrs << 32 | (s.underline as u64) << 40;
    let mut z = lo ^ hi.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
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
