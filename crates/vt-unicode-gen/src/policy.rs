//! The width policy and the packed per-code-point class.
//!
//! The policy is documented for users on `vt-core::unicode::width`; this is
//! its single implementation. Every rule cites its source.

use crate::ucd::{Eaw, Gc, Gcb, Props};

/// Width code: zero columns.
pub const W_ZERO: u16 = 0;
/// Width code: one column.
pub const W_NARROW: u16 = 1;
/// Width code: two columns.
pub const W_WIDE: u16 = 2;
/// Width code: East_Asian_Width A, one column unless `ambiguous_wide`.
pub const W_AMBIGUOUS: u16 = 3;

/// Bit layout of a packed class (u16). Emitted into the generated module so
/// vt-core decodes with the same constants.
pub const WIDTH_MASK: u16 = 0b11;
/// Grapheme_Cluster_Break value (see `Gcb`), 4 bits.
pub const GCB_SHIFT: u16 = 2;
/// Mask after shifting.
pub const GCB_MASK: u16 = 0xF;
/// Extended_Pictographic.
pub const EXT_PICT_BIT: u16 = 1 << 6;
/// Indic_Conjunct_Break (see `InCb`), 2 bits.
pub const INCB_SHIFT: u16 = 7;
/// Mask after shifting.
pub const INCB_MASK: u16 = 0b11;
/// Emoji = Yes (UTS #51 ED-3): VS16 after this code point requests emoji
/// presentation, which is two columns.
pub const EMOJI_BIT: u16 = 1 << 9;

/// Hangul Jamo medial vowels and final consonants (conjoining jamo that only
/// ever follow a leading consonant or a syllable; Unicode chapter 3.12).
fn is_conjoining_jamo_vt(cp: u32) -> bool {
    matches!(cp, 0x1160..=0x11FF | 0xD7B0..=0xD7FF)
}

/// The width code of a code point when it starts a cluster.
///
/// Order matters; the first matching rule wins.
pub fn width_code(cp: u32, p: &Props) -> u16 {
    // 1. Controls (C0, DEL, C1) never print: 0. The executor never passes
    //    them, but the table must have a defined answer.
    if p.gc == Gc::Cc {
        return W_ZERO;
    }
    // 2. Hangul leading consonants (Grapheme_Cluster_Break = L, which are all
    //    East_Asian_Width W) start a syllable block that is two columns. This
    //    includes U+115F HANGUL CHOSEONG FILLER, which is also
    //    Default_Ignorable but stands for an absent initial in a syllable
    //    whose vowel follows (Unicode chapter 3.12).
    if p.gcb == Gcb::L {
        return W_WIDE;
    }
    // 3. Zero width. U+00AD SOFT HYPHEN (Cf) is excluded: UAX #11 section 5
    //    lists it as East_Asian_Width A, and terminals show it as a hyphen.
    //    Prepended_Concatenation_Mark format characters (Cf with
    //    Grapheme_Cluster_Break = Prepend, for example U+0600 ARABIC NUMBER
    //    SIGN) are visible and spacing (UAX #44 PropList), so they are not
    //    zero width either.
    let visible_format = cp == 0xAD || (p.gc == Gc::Cf && p.gcb == Gcb::Prepend);
    if !visible_format
        && (matches!(p.gc, Gc::Mn | Gc::Me | Gc::Cf)
            || p.default_ignorable
            || is_conjoining_jamo_vt(cp))
    {
        return W_ZERO;
    }
    // 4. Wide: UAX #11 W and F, plus Emoji_Presentation (UTS #51 section 4:
    //    default emoji presentation is two columns in a terminal).
    if matches!(p.eaw, Eaw::W | Eaw::F) || p.emoji_presentation {
        return W_WIDE;
    }
    // 5. Ambiguous (UAX #11 section 5: narrow unless in an East Asian
    //    context, which `ambiguous_wide` selects). Private use is A.
    if p.eaw == Eaw::A {
        return W_AMBIGUOUS;
    }
    // 6. Everything else, including unassigned code points outside the ranges
    //    UAX #11 defaults to W: one column.
    W_NARROW
}

/// The packed class of a code point.
pub fn class(cp: u32, p: &Props) -> u16 {
    let mut c = width_code(cp, p);
    c |= (p.gcb as u16) << GCB_SHIFT;
    if p.extended_pictographic {
        c |= EXT_PICT_BIT;
    }
    c |= (p.incb as u16) << INCB_SHIFT;
    if p.emoji {
        c |= EMOJI_BIT;
    }
    c
}
