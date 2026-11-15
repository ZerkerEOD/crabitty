//! The 8-byte cell.
//!
//! Layout (`docs/specs/vt-core.md`, "Cell representation"):
//!
//! ```text
//!  bits  0..21  first code point of the grapheme cluster (0 = empty cell)
//!  bits 21..32  CellFlags (11 bits)
//!  next 32 bits StyleId into the grid's StyleTable
//! ```
//!
//! Anything that does not fit (the rest of a grapheme cluster, the hyperlink)
//! lives in the row's side table and is signalled by a flag, so a plain ASCII
//! cell is written with two 32-bit stores and no lookup.

use super::style::StyleId;

const SCALAR_BITS: u32 = 21;
const SCALAR_MASK: u32 = (1 << SCALAR_BITS) - 1;

/// Per-cell flags (11 bits are stored).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellFlags(u16);

impl CellFlags {
    /// No flag.
    pub const NONE: Self = Self(0);
    /// First column of a two-column character.
    pub const WIDE: Self = Self(1 << 0);
    /// Second column of a two-column character. Holds no code point.
    pub const SPACER: Self = Self(1 << 1);
    /// The last column of a row left empty because a wide character did not
    /// fit and wrapped to the next row. Reflow drops it when rejoining.
    pub const WRAP_SPACER: Self = Self(1 << 2);
    /// The cluster has more code points, stored in the row's side table.
    pub const GRAPHEME: Self = Self(1 << 3);
    /// The cell is part of an OSC 8 hyperlink stored in the row's side table.
    pub const HYPERLINK: Self = Self(1 << 4);
    /// Protected from selective erase (DECSCA 1, DEC STD 070; or SPA/EPA,
    /// ECMA-48 8.3.143 and 8.3.49).
    pub const PROTECTED: Self = Self(1 << 5);

    const STORED: u16 = (1 << (32 - SCALAR_BITS)) - 1;

    /// Raw bits.
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Builds flags from raw bits; bits beyond the 11 stored ones are dropped.
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits & Self::STORED)
    }

    /// All of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Union.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// `self` without `other`.
    #[must_use]
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl std::ops::BitOr for CellFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

/// One grid cell. Exactly 8 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct Cell {
    content: u32,
    style: StyleId,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 8);

impl Cell {
    /// An empty cell (never written, or erased) with the default style.
    pub const EMPTY: Self = Self {
        content: 0,
        style: StyleId::DEFAULT,
    };

    /// Builds a cell. `c` is the first code point of the cluster, or `None`
    /// for an empty cell.
    pub const fn new(c: Option<char>, style: StyleId, flags: CellFlags) -> Self {
        let scalar = match c {
            Some(c) => c as u32,
            None => 0,
        };
        Self {
            content: scalar | ((flags.0 as u32) << SCALAR_BITS),
            style,
        }
    }

    /// A cell holding the printable ASCII byte `b` (anything else becomes
    /// U+FFFD) with no flags. Branch-free, so a run of them vectorises.
    #[inline]
    pub(crate) const fn ascii(b: u8, style: StyleId) -> Self {
        let printable = b >= 0x20 && b < 0x7f;
        Self {
            content: if printable { b as u32 } else { 0xFFFD },
            style,
        }
    }

    /// An empty cell carrying `style` (an erased cell keeps the background
    /// that was current, ECMA-48 erase plus xterm background colour erase).
    pub const fn blank(style: StyleId) -> Self {
        Self { content: 0, style }
    }

    /// The first code point, or `None` for an empty cell or a spacer.
    pub fn ch(self) -> Option<char> {
        match self.content & SCALAR_MASK {
            0 => None,
            v => char::from_u32(v),
        }
    }

    /// The cell holds no code point.
    pub const fn is_empty(self) -> bool {
        self.content & SCALAR_MASK == 0
    }

    /// Flags.
    pub const fn flags(self) -> CellFlags {
        CellFlags::from_bits((self.content >> SCALAR_BITS) as u16)
    }

    /// Style id.
    pub const fn style_id(self) -> StyleId {
        self.style
    }

    /// The same cell with other flags.
    #[must_use]
    pub const fn with_flags(self, flags: CellFlags) -> Self {
        Self {
            content: (self.content & SCALAR_MASK) | ((flags.0 as u32) << SCALAR_BITS),
            style: self.style,
        }
    }

    /// The same cell with another style.
    #[must_use]
    pub const fn with_style(self, style: StyleId) -> Self {
        Self {
            content: self.content,
            style,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_constructor_matches_new() {
        for b in 0..=255u8 {
            let c = if (0x20..0x7f).contains(&b) {
                char::from(b)
            } else {
                char::REPLACEMENT_CHARACTER
            };
            assert_eq!(
                Cell::ascii(b, StyleId(3)),
                Cell::new(Some(c), StyleId(3), CellFlags::NONE),
                "{b:#x}"
            );
        }
    }

    #[test]
    fn packing_round_trips() {
        let c = Cell::new(
            Some('\u{10FFFF}'),
            StyleId(7),
            CellFlags::WIDE | CellFlags::PROTECTED,
        );
        assert_eq!(c.ch(), Some('\u{10FFFF}'));
        assert!(c.flags().contains(CellFlags::WIDE));
        assert!(c.flags().contains(CellFlags::PROTECTED));
        assert!(!c.flags().contains(CellFlags::SPACER));
        assert_eq!(c.style_id(), StyleId(7));
        assert!(Cell::EMPTY.is_empty());
        assert_eq!(Cell::EMPTY.ch(), None);
        assert_eq!(CellFlags::from_bits(u16::MAX).bits(), 0x7ff);
    }
}
