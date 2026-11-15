//! Character width and grapheme cluster boundaries.
//!
//! Pinned to **Unicode 18.0.0** ([`UNICODE_VERSION`]). The tables are
//! generated, committed Rust (`tables.rs`, produced by WP-unicode's generator
//! from the pinned UCD files, each checked by SHA-256) so the build needs no
//! network and no dependency. Changing the tables bumps
//! [`CONFORMANCE_REV`](crate::CONFORMANCE_REV), because cell positions depend
//! on them (ADR 0115 risk "Unicode width tables").
//!
//! Sources: UAX #11 (East Asian Width), UAX #29 (grapheme clusters, including
//! GB9c with `Indic_Conjunct_Break`), UTS #51 (`Emoji_Presentation`,
//! `Extended_Pictographic`), UAX #44 (`General_Category`,
//! `Default_Ignorable_Code_Point`).

/// The Unicode version of the generated tables.
pub const UNICODE_VERSION: (u8, u8, u8) = (18, 0, 0);

/// Column width of a code point when it starts a cluster, before any
/// cluster-level adjustment (spec "Width"):
///
/// - 0: `General_Category` Mn, Me, and Cf except U+00AD; ZWJ, variation
///   selectors, `Default_Ignorable_Code_Point`; Hangul medial vowels and final
///   consonants U+1160..=U+11FF and U+D7B0..=U+D7FF. Such a code point extends
///   the previous cluster when the grapheme rules allow; otherwise it is
///   stored alone in a width-1 cell.
/// - 2: `East_Asian_Width` W or F, or `Emoji_Presentation` = Yes; with
///   `ambiguous_wide`, also `East_Asian_Width` A.
/// - 1: everything else printable, including unassigned code points
///   (UAX #11 section 6.1 recommends treating unassigned code points in the
///   wide ranges as wide; the generator applies its listed ranges).
///
/// Controls never reach this function.
pub fn width(c: char, ambiguous_wide: bool) -> u8 {
    // Stub (WP-unicode): ASCII-only answer.
    let _ = ambiguous_wide;
    u8::from(!c.is_control())
}

/// Incremental UAX #29 extended-grapheme-cluster state, enough to decide
/// whether the next code point continues the current cluster. Small and
/// `Copy` so the executor can keep one per screen for the last printed cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GraphemeState {
    /// Grapheme_Cluster_Break class of the previous code point (table index).
    prev: u8,
    /// Regional indicators seen in the current run (parity for GB12/GB13).
    ri_count: u8,
    /// GB11: an Extended_Pictographic Extend* ZWJ sequence is open.
    emoji_zwj: bool,
    /// GB9c: Indic conjunct state (consonant seen, linker seen).
    incb: u8,
}

impl GraphemeState {
    /// The state after a cluster that cannot be extended (start of text, or
    /// after a control or cursor movement).
    pub const START: Self = Self {
        prev: 0,
        ri_count: 0,
        emoji_zwj: false,
        incb: 0,
    };

    /// Whether `c` continues the current cluster, updating the state either
    /// way (UAX #29 rules GB3 to GB999; GB1/GB2 are implied by
    /// [`GraphemeState::START`]).
    pub fn continues(&mut self, c: char) -> bool {
        // Stub (WP-unicode): every code point starts a new cluster.
        let _ = c;
        *self = Self::START;
        false
    }

    /// Whether `c` is VS16 (U+FE0F), which turns a preceding
    /// text-presentation emoji into a two-column cluster (UTS #51 section 4).
    pub fn is_emoji_presentation_selector(c: char) -> bool {
        c == '\u{FE0F}'
    }
}

/// Splits `s` into extended grapheme clusters with [`GraphemeState`]; for
/// tests (UAX #29 `GraphemeBreakTest.txt`) and embedders.
pub fn graphemes(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        let mut state = GraphemeState::START;
        let _ = state.continues(first);
        let mut end = rest.len();
        for (i, c) in chars {
            if !state.continues(c) {
                end = i;
                break;
            }
        }
        let (head, tail) = rest.split_at(end);
        rest = tail;
        Some(head)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_contract_holds_for_ascii() {
        assert_eq!(width('a', false), 1);
        assert_eq!(graphemes("ab").collect::<Vec<_>>(), ["a", "b"]);
        assert!(GraphemeState::is_emoji_presentation_selector('\u{FE0F}'));
    }
}
