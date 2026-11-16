//! Executor state shared by the term work packages, and the public read views
//! derived from it.
//!
//! Field ownership: each field names the work package that writes it. Other
//! packages may read any field.

use crate::grid::{HyperlinkId, Rgb, Screen, Style, StyleId};

/// Cursor shape set by DECSCUSR (`CSI Ps SP q`, xterm ctlseqs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorShape {
    /// 0, 1, 2: block.
    #[default]
    Block,
    /// 3, 4: underline.
    Underline,
    /// 5, 6: bar.
    Bar,
}

/// The cursor as the renderer and tests see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct CursorView {
    /// 0-based column in the active area.
    pub col: u16,
    /// 0-based row in the active area.
    pub row: u16,
    /// Wrap pending (DEC last-column flag).
    pub pending_wrap: bool,
    /// DECTCEM.
    pub visible: bool,
    /// DECSCUSR shape.
    pub shape: CursorShape,
    /// Blinking (DECSCUSR odd values, or mode 12).
    pub blinking: bool,
    /// The program chose the cursor style with DECSCUSR 1 to 6: false at
    /// power-on, after DECSCUSR 0 and after RIS. While false, `shape` and
    /// `blinking` are the engine's defaults and a host may draw its own
    /// configured style instead (renderer spec section 7.2).
    pub shape_chosen: bool,
}

/// OSC 7 working directory, from a `file://host/path` URI (RFC 8089).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WorkingDirectory {
    /// The host part; `None` when empty (local).
    pub host: Option<String>,
    /// The percent-decoded path. Not checked against the file system.
    pub path: String,
}

/// Counters of input the engine refused or truncated, for diagnostics and
/// fuzzing. Never reset except by [`Terminal::reset`](crate::Terminal::reset).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Stats {
    /// Sequences discarded because a buffer cap was reached.
    pub sequences_discarded: u64,
    /// CSI or DCS sequences with truncated parameters.
    pub params_truncated: u64,
    /// Reply sequences dropped because the reply buffer was full.
    pub replies_dropped: u64,
    /// Events dropped because the queue was full.
    pub events_dropped: u64,
    /// OSC 8 links rejected (scheme, length, bytes, or store full).
    pub hyperlinks_rejected: u64,
    /// Code points dropped from over-long grapheme clusters.
    pub graphemes_truncated: u64,
    /// [`Terminal::advance`](crate::Terminal::advance) calls refused by a
    /// display-mode terminal (release builds; remote-sessions spec 6.5).
    pub display_advance_refused: u64,
}

/// One of the 94- or 96-character sets a G-set can designate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Charset {
    /// US ASCII (`B`).
    #[default]
    Ascii,
    /// DEC Special Graphics (`0`), VT100 line drawing.
    DecSpecialGraphics,
    /// United Kingdom (`A`): `#` is `£`.
    Uk,
    /// DEC Supplemental (`<`, `%5`) in the GR position.
    DecSupplemental,
    /// DEC Technical (`>`).
    DecTechnical,
}

/// G0–G3 designations and invocations (ECMA-35 / ISO 2022 as used by DEC).
/// Written by WP-term-b.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Charsets {
    pub g: [Charset; 4],
    /// G-set invoked into GL (0..=3).
    pub gl: u8,
    /// G-set invoked into GR (0..=3); only affects U+00A0..=U+00FF.
    pub gr: u8,
    /// Pending single shift (SS2 = 2, SS3 = 3) for the next printed character.
    pub single_shift: Option<u8>,
}

/// The pen: rendition and per-character flags applied to printed cells.
/// Written by WP-term-b (SGR, DECSCA, OSC 8 sets `hyperlink`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Pen {
    pub style: Style,
    /// Cache of `style` interned in a grid; dropped on SGR. Never saved.
    pub style_id: Option<PenStyleCache>,
    pub protected: bool,
    pub hyperlink: Option<HyperlinkId>,
}

/// The pen's interned style id together with what it is valid for: the
/// screen whose table issued it and that table's collection generation
/// ([`crate::grid::StyleTable`]). While both match, the id is live and still
/// names the pen's style, so the hot path re-validates it with two integer
/// compares instead of comparing styles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PenStyleCache {
    pub id: StyleId,
    pub screen: Screen,
    pub generation: u64,
}

/// Which protection model the last protecting function selected
/// (WP-term-b). The grid has one `PROTECTED` cell flag, so the model is
/// terminal state: ISO protection (SPA/EPA, ECMA-48 8.3.143 and 8.3.49) is
/// honoured by ED, EL, ECH and DECERA (ECMA-48 ERM in its reset state,
/// PROTECT); DEC protection (DECSCA, DEC STD 070) only by DECSED, DECSEL
/// and DECSERA. xterm ctlseqs describes the two as distinct; the last one
/// used governs the protected cells on screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Protection {
    /// No protecting function used since power-on or reset.
    #[default]
    Off,
    /// SPA was used last.
    Iso,
    /// DECSCA 1 was used last.
    Dec,
}

/// Live cursor. Written by WP-term-a.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Cursor {
    pub row: u16,
    pub col: u16,
    pub pending_wrap: bool,
    pub pen: Pen,
}

/// DECSC state (DEC STD 070: position, rendition, character sets, origin
/// mode, pending wrap, selective-erase attribute). One per screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct SavedCursor {
    pub cursor: Cursor,
    pub charsets: Charsets,
    pub origin: bool,
}

/// Scroll margins, 0-based inclusive. Written by WP-term-b.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Margins {
    pub top: u16,
    pub bottom: u16,
    pub left: u16,
    pub right: u16,
}

/// Tab stops as a bit set over columns. Written by WP-term-a.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TabStops {
    pub bits: Vec<u64>,
}

impl TabStops {
    /// Stops every 8 columns (VT100 power-on).
    pub fn every_eight(cols: u16) -> Self {
        let mut bits = vec![0u64; usize::from(cols).div_ceil(64)];
        for c in (8..cols).step_by(8) {
            bits[usize::from(c / 64)] |= 1 << (c % 64);
        }
        Self { bits }
    }

    /// Whether `col` holds a stop.
    pub fn get(&self, col: u16) -> bool {
        self.bits
            .get(usize::from(col / 64))
            .is_some_and(|w| w & (1 << (col % 64)) != 0)
    }

    /// Sets or clears the stop at `col` (ignored outside the bit set).
    pub fn set(&mut self, col: u16, on: bool) {
        if let Some(w) = self.bits.get_mut(usize::from(col / 64)) {
            if on {
                *w |= 1 << (col % 64);
            } else {
                *w &= !(1 << (col % 64));
            }
        }
    }

    /// Clears every stop (TBC 3).
    pub fn clear_all(&mut self) {
        self.bits.iter_mut().for_each(|w| *w = 0);
    }

    /// Resize (spec 6): stops on existing columns stay, columns beyond the
    /// old width get the default stop every 8.
    pub fn resize(&mut self, old_cols: u16, new_cols: u16) {
        self.bits.resize(usize::from(new_cols).div_ceil(64), 0);
        for c in old_cols..new_cols {
            self.set(c, c % 8 == 0 && c > 0);
        }
        for c in new_cols..(self.bits.len() as u16).saturating_mul(64) {
            self.set(c, false);
        }
    }
}

/// The last mouse report sent, for dropping repeated motion in the same
/// position (xterm ctlseqs "Button-event tracking": "Motion events are
/// reported only if the mouse pointer has moved to a different character
/// cell"). Written by WP-input. Input-side memory, not part of a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LastMouseReport {
    /// Tracking and encoding in force when it was sent; a report made under
    /// other modes never suppresses one.
    pub tracking: crate::input::MouseTracking,
    pub encoding: crate::input::MouseEncoding,
    /// The cell, or under mode 1016 the pixel, that was reported.
    pub position: MousePosition,
}

/// A reported mouse position: a cell, or a pixel under SGR-Pixels (1016).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MousePosition {
    Cell(u16, u16),
    Pixel(u32, u32),
}

/// Colour overrides from OSC 4/5/10/11/12. Written by WP-osc.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ColorOverrides {
    pub palette: Vec<(u8, Rgb)>,
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    pub cursor: Option<Rgb>,
    /// xterm special colours (OSC 5, or OSC 4 with index 256 + n): bold,
    /// underline, blink, reverse, italic. Stored and reported only; the
    /// renderer does not use them.
    pub special: [Option<Rgb>; SPECIAL_COLORS],
}

/// Number of xterm special colours (ctlseqs OSC 5: colorBD, colorUL,
/// colorBL, colorRV, colorIT).
pub(crate) const SPECIAL_COLORS: usize = 5;
