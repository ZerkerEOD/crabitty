//! Character width and grapheme cluster boundaries.
//!
//! Pinned to **Unicode 18.0.0** ([`UNICODE_VERSION`]). The tables are
//! generated, committed Rust (`tables.rs`, produced by
//! `crates/vt-unicode-gen` from the pinned UCD files, each checked by
//! SHA-256) so the build needs no network and no dependency. Changing the
//! tables bumps [`CONFORMANCE_REV`](crate::CONFORMANCE_REV), because cell
//! positions depend on them (ADR 0115 risk "Unicode width tables").
//!
//! Sources: UAX #11 (East Asian Width), UAX #29 (grapheme clusters, including
//! GB9c with `Indic_Conjunct_Break`), UTS #51 (`Emoji_Presentation`,
//! `Extended_Pictographic`), UAX #44 (`General_Category`,
//! `Default_Ignorable_Code_Point`).
//!
//! # Table
//!
//! One three-level lookup table maps every code point to a packed class
//! (width code, `Grapheme_Cluster_Break`, `Extended_Pictographic`,
//! `Indic_Conjunct_Break`, `Emoji`). Identical blocks are stored once; the
//! block sizes are chosen by the generator for the smallest total, which is
//! [`TABLE_BYTES`] bytes of static data. A lookup is three dependent loads
//! plus one into the class array, with no branches on the data; ASCII never
//! touches the table in [`width`].

#[rustfmt::skip]
mod tables;

use tables::{
    CLASSES, EMOJI_BIT, EXT_PICT_BIT, GCB_CONTROL, GCB_CR, GCB_EXTEND, GCB_L, GCB_LF, GCB_LV,
    GCB_LVT, GCB_MASK, GCB_OTHER, GCB_PREPEND, GCB_RI, GCB_SHIFT, GCB_SPACING_MARK, GCB_T, GCB_V,
    GCB_ZWJ, INCB_CONSONANT, INCB_EXTEND, INCB_LINKER, INCB_MASK, INCB_SHIFT, LEAF, LO_BITS, MID,
    MID_BITS, TOP, W_AMBIGUOUS, W_NARROW, W_WIDE, W_ZERO, WIDTH_MASK,
};

/// The Unicode version of the generated tables.
pub const UNICODE_VERSION: (u8, u8, u8) = tables::VERSION;

/// Bytes of static data in the generated lookup table (all levels plus the
/// class array).
pub const TABLE_BYTES: usize = tables::TABLE_BYTES;

/// The packed class of `c`. Total over every `char`: every index is checked
/// and an impossible miss yields class 0 instead of a panic.
#[inline]
fn class(c: char) -> u16 {
    let cp = c as u32;
    let lo_mask = (1u32 << LO_BITS) - 1;
    let mid_mask = (1u32 << MID_BITS) - 1;
    let top = TOP
        .get((cp >> (LO_BITS + MID_BITS)) as usize)
        .map_or(0, |&v| u32::from(v));
    let mid = MID
        .get(((top << MID_BITS) | ((cp >> LO_BITS) & mid_mask)) as usize)
        .map_or(0, |&v| u32::from(v));
    let leaf = LEAF
        .get(((mid << LO_BITS) | (cp & lo_mask)) as usize)
        .map_or(0, |&v| usize::from(v));
    CLASSES.get(leaf).copied().unwrap_or(0)
}

/// The packed properties of one code point, read from the table once and
/// shared by [`width_with`] and [`GraphemeState::continues_with`] (the
/// executor needs both for every printed code point).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Props {
    cp: u32,
    class: u16,
}

/// Class bits that must be zero apart from GCB Other for a "plain" code
/// point: `Grapheme_Cluster_Break` Other, not `Extended_Pictographic`,
/// `Indic_Conjunct_Break` None.
const PLAIN_MASK: u16 = (GCB_MASK << GCB_SHIFT) | EXT_PICT_BIT | (INCB_MASK << INCB_SHIFT);
const PLAIN: u16 = (GCB_OTHER as u16) << GCB_SHIFT;

impl Props {
    /// `Grapheme_Cluster_Break` Other, not `Extended_Pictographic`, InCB
    /// None: such a code point starts a new cluster after anything except
    /// Prepend (see [`GraphemeState::continues_with`]).
    #[inline]
    pub(crate) fn is_plain(self) -> bool {
        self.class & PLAIN_MASK == PLAIN
    }
}

/// The properties of `c` (one table read).
#[inline]
pub(crate) fn props(c: char) -> Props {
    Props {
        cp: c as u32,
        class: class(c),
    }
}

/// [`width`] from already looked-up properties.
#[inline]
pub(crate) fn width_with(p: Props, ambiguous_wide: bool) -> u8 {
    if p.cp < 0x7F {
        return u8::from(p.cp >= 0x20);
    }
    match p.class & WIDTH_MASK {
        W_ZERO => 0,
        W_NARROW => 1,
        W_WIDE => 2,
        W_AMBIGUOUS => 1 + u8::from(ambiguous_wide),
        _ => 1,
    }
}

#[inline]
fn gcb_of(class: u16) -> u8 {
    ((class >> GCB_SHIFT) & GCB_MASK) as u8
}

#[inline]
fn incb_of(class: u16) -> u8 {
    ((class >> INCB_SHIFT) & INCB_MASK) as u8
}

/// Column width of a code point when it starts a cluster, before any
/// cluster-level adjustment (spec "Width"). O(1): ASCII returns before any
/// table access; everything else is one lookup in the generated table. No
/// allocation, no panic for any `char`.
///
/// The rules, first match wins:
///
/// 1. **0 for controls** (`General_Category` Cc: C0, DEL, C1). Controls never
///    reach this function from the executor; the answer is defined anyway.
/// 2. **2 for Hangul leading consonants** (`Grapheme_Cluster_Break` = L,
///    U+1100..=U+115F and U+A960..=U+A97C, all `East_Asian_Width` W). This
///    includes U+115F HANGUL CHOSEONG FILLER although it is
///    `Default_Ignorable_Code_Point`: it stands for an absent initial in a
///    syllable whose vowel follows (Unicode chapter 3.12, conjoining jamo).
/// 3. **0 for zero-width code points**: `General_Category` Mn, Me and Cf
///    (this includes ZWJ U+200D, ZWNJ, ZWSP U+200B, bidi controls, word
///    joiner, BOM), every `Default_Ignorable_Code_Point` (UAX #44 section
///    5.3; this includes the variation selectors VS1..VS256, the tag
///    characters, U+3164 and U+FFA0 Hangul fillers, and the *unassigned*
///    default-ignorable ranges such as U+2065 and U+E0080..U+E0FFF), and the
///    Hangul medial vowels and final consonants U+1160..=U+11FF and
///    U+D7B0..=U+D7FF (UAX #29 L/V/T jamo: they only ever extend a syllable).
///    Two Cf exceptions keep their `East_Asian_Width`:
///    - U+00AD SOFT HYPHEN is rendered as a hyphen in a terminal (it is
///      `East_Asian_Width` A per UAX #11, so 1, or 2 with `ambiguous_wide`);
///    - prepended concatenation marks (Cf with `Grapheme_Cluster_Break`
///      Prepend, for example U+0600 ARABIC NUMBER SIGN, U+070F, U+110BD)
///      are visible spacing signs (UAX #44 `Prepended_Concatenation_Mark`):
///      1.
///
///    A zero-width code point extends the previous cluster when the grapheme
///    rules allow; otherwise it is stored alone in a width-1 cell (see
///    [`cluster_width`]).
/// 4. **2 for wide**: `East_Asian_Width` W or F (UAX #11 section 4), or
///    `Emoji_Presentation` = Yes (UTS #51 section 4: default emoji
///    presentation, two columns). This includes unassigned code points that
///    UAX #11 section 4.2 defaults to W (the CJK ideograph blocks, planes 2
///    and 3; `EastAsianWidth.txt` lists them).
/// 5. **Ambiguous** (`East_Asian_Width` A, UAX #11 section 5): 1, or 2 when
///    `ambiguous_wide` (East Asian legacy context). Private-use code points
///    (U+E000..U+F8FF, planes 15 and 16) are A and follow this rule.
/// 6. **1 for everything else printable**, including unassigned code points
///    outside the default-W ranges, noncharacters, and U+2028/U+2029.
pub fn width(c: char, ambiguous_wide: bool) -> u8 {
    let cp = c as u32;
    if cp < 0x7F {
        return u8::from(cp >= 0x20);
    }
    width_with(
        Props {
            cp,
            class: class(c),
        },
        ambiguous_wide,
    )
}

/// Whether `second`, directly after `base` in the same cluster, gives the
/// cluster emoji presentation, which is two columns (UTS #51 section 4):
///
/// - `second` is VS16 U+FE0F and `base` has `Emoji` = Yes (an emoji
///   presentation sequence, UTS #51 ED-9a). `Emoji` is wider than
///   `Extended_Pictographic`: it includes the keycap bases `#`, `*` and
///   `0`..`9`, whose RGI keycap sequences (`#` VS16 U+20E3) are emoji;
/// - `second` is an `Emoji_Modifier` (U+1F3FB..=U+1F3FF, the skin tones) and
///   `base` has `Emoji` = Yes (an emoji modifier sequence, ED-13, which UTS #51
///   section 2.4 says is displayed as emoji, for example U+270C U+1F3FD).
///
/// The executor calls this when the second code point joins a cluster whose
/// first code point has [`width`] 1. VS15 (U+FE0E) never narrows a base that
/// is already wide.
pub fn emoji_widens(base: char, second: char) -> bool {
    let presents = GraphemeState::is_emoji_presentation_selector(second)
        || ('\u{1F3FB}'..='\u{1F3FF}').contains(&second);
    presents && class(base) & EMOJI_BIT != 0
}

/// Column width of a whole extended grapheme cluster (the cell the grid
/// stores it in):
///
/// - empty: 0;
/// - the [`width`] of its first code point;
/// - at least 1 when the first code point is zero width and not a control (a
///   lone zero-width code point is stored alone in a width-1 cell, spec
///   section 4 "Grapheme clusters");
/// - 2 when the first code point is 1 wide and [`emoji_widens`] holds for the
///   first two (UTS #51 emoji presentation and modifier sequences). VS15
///   never narrows a base that is wide by `East_Asian_Width` or
///   `Emoji_Presentation`.
///
/// Allocation-free; `cluster` is normally one item of [`graphemes`].
pub fn cluster_width(cluster: &str, ambiguous_wide: bool) -> u8 {
    let mut chars = cluster.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    let mut w = width(first, ambiguous_wide);
    if w == 0 && !first.is_control() {
        w = 1;
    }
    if w == 1
        && chars
            .next()
            .is_some_and(|second| emoji_widens(first, second))
    {
        w = 2;
    }
    w
}

/// Incremental UAX #29 extended-grapheme-cluster state, enough to decide
/// whether the next code point continues the current cluster. Small and
/// `Copy` so the executor can keep one per screen for the last printed cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GraphemeState {
    /// Grapheme_Cluster_Break class of the previous code point (table value;
    /// 0 is "start of text", which breaks before anything: GB1).
    prev: u8,
    /// Parity of the run of regional indicators ending at the previous code
    /// point (GB12/GB13): 1 when odd.
    ri_count: u8,
    /// GB11: the text so far ends with `\p{Extended_Pictographic} Extend*`,
    /// optionally followed by one ZWJ (then `prev` is ZWJ).
    emoji_zwj: bool,
    /// GB9c: 1 when the text so far ends with
    /// `\p{InCB=Linker} \p{InCB=Extend}*`, else 0.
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

    /// The state after a plain code point ([`Props::is_plain`]), whatever
    /// came before it.
    pub(crate) const AFTER_PLAIN: Self = Self {
        prev: GCB_OTHER,
        ri_count: 0,
        emoji_zwj: false,
        incb: 0,
    };

    /// Whether a plain code point ([`Props::is_plain`]) continues the
    /// current cluster: only after Prepend (UAX #29 GB9b).
    #[inline]
    pub(crate) fn joins_plain(&self) -> bool {
        self.prev == GCB_PREPEND
    }

    /// Whether `c` continues the current cluster, updating the state either
    /// way (UAX #29 rules GB3 to GB999; GB1/GB2 are implied by
    /// [`GraphemeState::START`]). Allocation-free and total: any `char` in any
    /// state.
    pub fn continues(&mut self, c: char) -> bool {
        // Printable ASCII is plain (GCB Other, not ExtPict, InCB None) and
        // needs no table read.
        if (' '..='~').contains(&c) {
            let join = self.joins_plain();
            *self = Self::AFTER_PLAIN;
            return join;
        }
        self.continues_with(props(c))
    }

    /// [`GraphemeState::continues`] from already looked-up properties.
    #[inline]
    pub(crate) fn continues_with(&mut self, p: Props) -> bool {
        // Fast path: a code point that is Grapheme_Cluster_Break Other, not
        // Extended_Pictographic and InCB None (all printable ASCII, most
        // letters, CJK, box drawing) breaks after anything except Prepend
        // (GB9b; GB1/GB4 break, no other rule can apply to it), and leaves
        // the plain Other state.
        if p.is_plain() {
            let join = self.joins_plain();
            *self = Self::AFTER_PLAIN;
            return join;
        }
        self.continues_slow(p.class)
    }

    fn continues_slow(&mut self, class: u16) -> bool {
        let cur = gcb_of(class);
        let pict = class & EXT_PICT_BIT != 0;
        let incb = incb_of(class);
        let prev = self.prev;

        let join = self.no_break(cur, pict, incb);

        // State after `c`; these are properties of the text, independent of
        // where the boundaries fall.
        self.emoji_zwj = if pict {
            true
        } else if cur == GCB_EXTEND || cur == GCB_ZWJ {
            // Extend keeps an open ExtPict Extend* run; one ZWJ may end it.
            self.emoji_zwj && prev != GCB_ZWJ
        } else {
            false
        };
        self.incb = match incb {
            INCB_LINKER => 1,
            INCB_EXTEND => self.incb,
            _ => 0,
        };
        self.ri_count = if cur == GCB_RI {
            (self.ri_count ^ 1) & 1
        } else {
            0
        };
        self.prev = cur;
        join
    }

    /// The UAX #29 decision between the previous code point and one with
    /// `Grapheme_Cluster_Break` `cur`, in rule order; true means "no break".
    fn no_break(&self, cur: u8, pict: bool, incb: u8) -> bool {
        let prev = self.prev;
        // GB1: start of text.
        if prev == 0 {
            return false;
        }
        // GB3
        if prev == GCB_CR && cur == GCB_LF {
            return true;
        }
        // GB4, GB5
        if matches!(prev, GCB_CONTROL | GCB_CR | GCB_LF)
            || matches!(cur, GCB_CONTROL | GCB_CR | GCB_LF)
        {
            return false;
        }
        // GB6, GB7, GB8: Hangul syllable sequences.
        let hangul = (prev == GCB_L && matches!(cur, GCB_L | GCB_V | GCB_LV | GCB_LVT))
            || (matches!(prev, GCB_LV | GCB_V) && matches!(cur, GCB_V | GCB_T))
            || (matches!(prev, GCB_LVT | GCB_T) && cur == GCB_T);
        // GB9, GB9a, GB9b
        let extend = matches!(cur, GCB_EXTEND | GCB_ZWJ | GCB_SPACING_MARK) || prev == GCB_PREPEND;
        // GB9c: \p{InCB=Linker} \p{InCB=Extend}* × \p{InCB=Consonant}
        let conjunct = self.incb != 0 && incb == INCB_CONSONANT;
        // GB11: \p{Extended_Pictographic} Extend* ZWJ × \p{Extended_Pictographic}
        let emoji = prev == GCB_ZWJ && self.emoji_zwj && pict;
        // GB12, GB13: an odd run of regional indicators before this one.
        let flag = prev == GCB_RI && cur == GCB_RI && self.ri_count & 1 == 1;
        // GB999 otherwise.
        hangul || extend || conjunct || emoji || flag
    }

    /// Whether `c` is VS16 (U+FE0F), which turns a preceding
    /// text-presentation emoji into a two-column cluster (UTS #51 section 4).
    pub fn is_emoji_presentation_selector(c: char) -> bool {
        c == '\u{FE0F}'
    }

    /// The state packed into a `u32` for snapshots: byte 0 the previous
    /// class, byte 1 the regional-indicator parity, byte 2 the ZWJ-sequence
    /// flag, byte 3 the conjunct flag. Stable within one
    /// [`CONFORMANCE_REV`](crate::CONFORMANCE_REV).
    pub fn to_raw(self) -> u32 {
        u32::from(self.prev)
            | u32::from(self.ri_count) << 8
            | u32::from(self.emoji_zwj) << 16
            | u32::from(self.incb) << 24
    }

    /// Unpacks [`GraphemeState::to_raw`]; `None` if any field is out of its
    /// range (the value comes from an untrusted snapshot).
    pub fn from_raw(raw: u32) -> Option<Self> {
        let [prev, ri_count, zwj, incb] = raw.to_le_bytes();
        if u16::from(prev) > GCB_MASK || ri_count > 1 || zwj > 1 || incb > 1 {
            return None;
        }
        Some(Self {
            prev,
            ri_count,
            emoji_zwj: zwj == 1,
            incb,
        })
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
    fn ascii_contract() {
        assert_eq!(width('a', false), 1);
        assert_eq!(graphemes("ab").collect::<Vec<_>>(), ["a", "b"]);
        assert!(GraphemeState::is_emoji_presentation_selector('\u{FE0F}'));
    }

    #[test]
    fn ascii_fast_path_matches_table() {
        for b in 0x20u8..0x7F {
            let c = b as char;
            assert_eq!(class(c) & WIDTH_MASK, W_NARROW);
            assert_eq!(class(c) & EXT_PICT_BIT, 0);
            assert_eq!(incb_of(class(c)), 0);
            assert_eq!(gcb_of(class(c)), GCB_OTHER);
        }
    }

    /// The reference: the rule chain alone, without the plain-Other fast
    /// path or the ASCII shortcut.
    fn continues_reference(s: &mut GraphemeState, c: char) -> bool {
        s.continues_slow(class(c))
    }

    #[test]
    fn plain_fast_path_equals_rule_chain() {
        // Every code point after every reachable kind of state: the state
        // after each code point of a sample covering every GCB value, InCB
        // value, Extended_Pictographic and RI parity.
        let samples: Vec<char> = "a\r\n\u{1}\u{301}\u{200D}\u{1F1E6}\u{1F1E6}\u{600}\u{903}\u{1100}\u{1161}\u{11A8}\u{AC00}\u{AC01}\u{915}\u{94D}\u{1F600}\u{FE0F}\u{4E00}"
            .chars()
            .collect();
        let mut states = vec![GraphemeState::START];
        for &a in &samples {
            for &b in &samples {
                let mut s = GraphemeState::START;
                let _ = continues_reference(&mut s, a);
                let _ = continues_reference(&mut s, b);
                states.push(s);
                let _ = continues_reference(&mut s, a);
                states.push(s);
            }
        }
        states.sort_by_key(|s| s.to_raw());
        states.dedup();
        for cp in 0..=0x10FFFFu32 {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            for &s0 in &states {
                let (mut fast, mut slow) = (s0, s0);
                assert_eq!(
                    fast.continues(c),
                    continues_reference(&mut slow, c),
                    "{cp:#x} after {s0:?}"
                );
                assert_eq!(fast, slow, "{cp:#x} after {s0:?}");
            }
            assert_eq!(width_with(props(c), false), width(c, false));
            assert_eq!(width_with(props(c), true), width(c, true));
        }
    }

    #[test]
    fn raw_state_round_trips_and_rejects_bad_fields() {
        let mut s = GraphemeState::START;
        for c in "\u{1F468}\u{200D}\u{1F469}\u{1F1E6}\u{0915}\u{094D}".chars() {
            let _ = s.continues(c);
            assert_eq!(GraphemeState::from_raw(s.to_raw()), Some(s));
        }
        assert_eq!(GraphemeState::from_raw(0), Some(GraphemeState::START));
        assert_eq!(GraphemeState::from_raw(16), None);
        assert_eq!(GraphemeState::from_raw(2 << 8), None);
        assert_eq!(GraphemeState::from_raw(2 << 16), None);
        assert_eq!(GraphemeState::from_raw(2 << 24), None);
    }

    #[test]
    fn table_size_is_reported() {
        const { assert!(TABLE_BYTES > 0 && TABLE_BYTES < 64 * 1024) };
    }
}
