//! Width tests: a sweep over every code point checked against the committed
//! `EastAsianWidth.txt` (UAX #11) and `emoji-test.txt` subset (UTS #51), and
//! one explicit test per edge-case policy of `unicode::width`.

use std::collections::HashSet;

use hermitty_vt_core::unicode::{UNICODE_VERSION, cluster_width, emoji_widens, graphemes, width};

const EAW_FILE: &str = include_str!("data/EastAsianWidth.txt");
const EMOJI_FILE: &str = include_str!("data/emoji-test-fully-qualified.txt");

fn chr(cp: u32) -> char {
    char::from_u32(cp).expect("scalar value")
}

/// East_Asian_Width per code point from the committed file. Unlisted code
/// points are N (file header and UAX #11 section 4.2; the file lists the
/// default-W unassigned ranges explicitly).
fn eaw_table() -> Vec<&'static str> {
    let mut t = vec!["N"; 0x11_0000];
    for line in EAW_FILE.lines() {
        let data = line.split('#').next().unwrap_or("").trim();
        if data.is_empty() {
            continue;
        }
        let (range, value) = data.split_once(';').expect("two fields");
        let range = range.trim();
        let (lo, hi) = match range.split_once("..") {
            Some((a, b)) => (a, b),
            None => (range, range),
        };
        let lo = u32::from_str_radix(lo, 16).expect("hex") as usize;
        let hi = u32::from_str_radix(hi, 16).expect("hex") as usize;
        for v in &mut t[lo..=hi] {
            *v = match value.trim() {
                "A" => "A",
                "F" => "F",
                "H" => "H",
                "N" => "N",
                "Na" => "Na",
                "W" => "W",
                other => panic!("unknown East_Asian_Width {other}"),
            };
        }
    }
    t
}

/// The RGI emoji sequences (fully-qualified and component) from the subset.
fn emoji_sequences() -> Vec<String> {
    EMOJI_FILE
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let cps = l.split(';').next().expect("field");
            cps.split_whitespace()
                .map(|h| chr(u32::from_str_radix(h, 16).expect("hex")))
                .collect()
        })
        .collect()
}

/// Code points the policy makes zero width although UAX #11 says W or F.
/// Each is a nonspacing mark (Mn) or Default_Ignorable_Code_Point, which UAX
/// #11 section 4 leaves to the rendering context.
const ZERO_WIDTH_DESPITE_WIDE: &[(u32, u32, &str)] = &[
    (0x302A, 0x302D, "Mn: ideographic tone marks"),
    (0x3099, 0x309A, "Mn: combining kana voiced sound marks"),
    (0x3164, 0x3164, "Default_Ignorable: HANGUL FILLER"),
    (0x16FE4, 0x16FE4, "Mn: KHITAN SMALL SCRIPT FILLER"),
];

#[test]
fn data_files_are_for_the_pinned_version() {
    let (a, b, c) = UNICODE_VERSION;
    assert!(EAW_FILE.starts_with(&format!("# EastAsianWidth-{a}.{b}.{c}.txt")));
    assert!(EMOJI_FILE.contains(&format!("# Version: {a}.{b}")));
}

#[test]
fn sweep_against_east_asian_width_and_emoji_test() {
    let eaw = eaw_table();
    let emoji_singles: HashSet<char> = emoji_sequences()
        .iter()
        .filter_map(|s| {
            let mut it = s.chars();
            let c = it.next()?;
            it.next().is_none().then_some(c)
        })
        .collect();
    let zero_despite_wide = |cp: u32| {
        ZERO_WIDTH_DESPITE_WIDE
            .iter()
            .any(|&(lo, hi, _)| (lo..=hi).contains(&cp))
    };
    let mut counts = [0usize; 3];
    for cp in 0..=0x10_FFFFu32 {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        let narrow = width(c, false);
        let wide = width(c, true);
        assert!(narrow <= 2 && wide <= 2, "U+{cp:04X}: width out of range");
        counts[narrow as usize] += 1;
        match eaw[cp as usize] {
            "W" | "F" => {
                let want = if zero_despite_wide(cp) { 0 } else { 2 };
                assert_eq!(narrow, want, "U+{cp:04X} is East_Asian_Width W/F");
                assert_eq!(wide, want, "U+{cp:04X}: ambiguous flag changed a W/F width");
            }
            "A" => {
                // UAX #11 section 5: narrow by default, wide in East Asian context.
                let want_wide = if narrow == 1 { 2 } else { narrow };
                assert!(narrow <= 1 || emoji_singles.contains(&c), "U+{cp:04X} is A");
                if narrow == 1 {
                    assert_eq!(wide, want_wide, "U+{cp:04X} is A: wide with ambiguous_wide");
                }
            }
            _ => {
                assert_eq!(
                    narrow, wide,
                    "U+{cp:04X}: ambiguous flag changed an N/Na/H width"
                );
                let is_ri = (0x1F1E6..=0x1F1FF).contains(&cp);
                if narrow == 2 {
                    assert!(
                        emoji_singles.contains(&c) || is_ri,
                        "U+{cp:04X} is N/Na/H but wide, and not a default-emoji-presentation emoji"
                    );
                }
            }
        }
        if emoji_singles.contains(&c) {
            assert_eq!(narrow, 2, "U+{cp:04X} is a fully-qualified single emoji");
        }
    }
    println!(
        "width sweep (ambiguous narrow): {} zero, {} one, {} two columns",
        counts[0], counts[1], counts[2]
    );
}

#[test]
fn every_fully_qualified_emoji_is_one_two_column_cluster() {
    let seqs = emoji_sequences();
    assert!(seqs.len() > 3000, "suspiciously few emoji: {}", seqs.len());
    let mut bad = Vec::new();
    for s in &seqs {
        let n = graphemes(s).count();
        let w = cluster_width(s, false);
        if n != 1 || w != 2 || cluster_width(s, true) != 2 {
            bad.push(format!(
                "{:04X?}: {n} clusters, width {w}",
                s.chars().map(|c| c as u32).collect::<Vec<_>>()
            ));
        }
    }
    println!(
        "emoji-test: {} of {} RGI sequences are one 2-column cluster",
        seqs.len() - bad.len(),
        seqs.len()
    );
    assert!(
        bad.is_empty(),
        "{} failures:\n{}",
        bad.len(),
        bad.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn ascii() {
    for b in 0x20u8..0x7F {
        assert_eq!(width(b as char, false), 1);
        assert_eq!(width(b as char, true), 1);
    }
}

/// Policy: C0, DEL and C1 controls (General_Category Cc) are 0. The executor
/// never prints them; the table still answers.
#[test]
fn controls_are_zero() {
    for cp in (0..0x20).chain(0x7F..0xA0) {
        assert_eq!(width(chr(cp), false), 0, "U+{cp:04X}");
        assert_eq!(width(chr(cp), true), 0, "U+{cp:04X}");
    }
}

/// Policy: U+00AD SOFT HYPHEN is a Cf exception: shown as a hyphen, so it
/// keeps its East_Asian_Width A (1, or 2 with `ambiguous_wide`).
#[test]
fn soft_hyphen() {
    assert_eq!(width('\u{AD}', false), 1);
    assert_eq!(width('\u{AD}', true), 2);
}

/// Policy: Hangul leading consonants (L) are 2, vowels (V) and trailing
/// consonants (T) of conjoining jamo are 0, precomposed syllables are 2.
#[test]
fn hangul_jamo() {
    for cp in [0x1100, 0x115E, 0x115F, 0xA960, 0xA97C, 0xAC00, 0xD7A3] {
        assert_eq!(width(chr(cp), false), 2, "U+{cp:04X}");
    }
    for cp in [
        0x1160, 0x11A2, 0x11A7, 0x11A8, 0x11FF, 0xD7B0, 0xD7C6, 0xD7CB, 0xD7FB,
    ] {
        assert_eq!(width(chr(cp), false), 0, "U+{cp:04X}");
    }
    // A decomposed syllable is one two-column cluster.
    assert_eq!(cluster_width("\u{1100}\u{1161}\u{11A8}", false), 2);
    // HALFWIDTH HANGUL FILLER and HANGUL FILLER are default-ignorable.
    assert_eq!(width('\u{FFA0}', false), 0);
    assert_eq!(width('\u{3164}', false), 0);
}

/// Policy: zero-width code points (Mn, Me, Cf other than U+00AD and the
/// prepended concatenation marks, Default_Ignorable_Code_Point) are 0; a
/// cluster that starts with one occupies one cell.
#[test]
fn zero_width_code_points() {
    for cp in [
        0x0300, 0x036F, 0x20DD, 0x200B, 0x200C, 0x200D, 0x200E, 0x2060, 0x2064, 0xFEFF, 0x034F,
        0x180E, 0xE0001, 0xE0020, 0xE007F, 0x1D173,
    ] {
        assert_eq!(width(chr(cp), false), 0, "U+{cp:04X}");
        assert_eq!(width(chr(cp), true), 0, "U+{cp:04X}");
    }
    assert_eq!(cluster_width("\u{200B}", false), 1);
    assert_eq!(cluster_width("\u{0301}", false), 1);
    assert_eq!(cluster_width("e\u{0301}", false), 1);
    assert_eq!(cluster_width("", false), 0);
}

/// Policy: prepended concatenation marks (Cf, Grapheme_Cluster_Break Prepend,
/// for example U+0600 ARABIC NUMBER SIGN) are visible and one column.
#[test]
fn prepended_concatenation_marks() {
    for cp in [0x0600, 0x0605, 0x06DD, 0x070F, 0x110BD] {
        assert_eq!(width(chr(cp), false), 1, "U+{cp:04X}");
    }
}

/// Policy: variation selectors are 0 on their own (Mn, Default_Ignorable).
/// VS16 after an Emoji=Yes base widens the cluster to 2 (UTS #51 section 4,
/// emoji presentation sequence). VS15 never narrows: a base that is wide by
/// East_Asian_Width stays 2.
#[test]
fn variation_selectors() {
    for cp in [0xFE00, 0xFE0E, 0xFE0F, 0xE0100, 0xE01EF] {
        assert_eq!(width(chr(cp), false), 0, "U+{cp:04X}");
    }
    assert_eq!(width('\u{263A}', false), 1);
    assert!(emoji_widens('\u{263A}', '\u{FE0F}'));
    assert!(!emoji_widens('\u{263A}', '\u{FE0E}'));
    assert_eq!(cluster_width("\u{263A}\u{FE0F}", false), 2);
    assert_eq!(cluster_width("\u{263A}\u{FE0E}", false), 1);
    assert_eq!(cluster_width("#\u{FE0F}\u{20E3}", false), 2);
    assert_eq!(cluster_width("\u{231A}\u{FE0E}", false), 2);
    // VS16 after a non-emoji base does nothing.
    assert!(!emoji_widens('a', '\u{FE0F}'));
    assert_eq!(cluster_width("a\u{FE0F}", false), 1);
}

/// Policy: an emoji modifier sequence with a text-default base is two columns
/// (UTS #51 ED-13, section 2.4).
#[test]
fn emoji_modifier_sequences() {
    assert_eq!(width('\u{270C}', false), 1);
    assert!(emoji_widens('\u{270C}', '\u{1F3FD}'));
    assert_eq!(cluster_width("\u{270C}\u{1F3FD}", false), 2);
    // A lone modifier is a wide emoji in its own right.
    assert_eq!(width('\u{1F3FB}', false), 2);
    // A modifier after a letter does not widen the letter.
    assert!(!emoji_widens('a', '\u{1F3FB}'));
}

/// Policy: unassigned code points are 1, except where UAX #11 defaults them
/// to W (CJK ideograph blocks, planes 2 and 3), and except unassigned
/// Default_Ignorable_Code_Point ranges, which are 0.
#[test]
fn unassigned() {
    assert_eq!(width('\u{0378}', false), 1);
    assert_eq!(width('\u{2FFFD}', false), 2);
    assert_eq!(width('\u{3FFFD}', false), 2);
    assert_eq!(width('\u{2FFFE}', false), 1);
    assert_eq!(width('\u{FFFF}', false), 1);
    assert_eq!(width('\u{10FFFF}', false), 1);
    assert_eq!(width('\u{2065}', false), 0);
    assert_eq!(width('\u{E0080}', false), 0);
    assert_eq!(width('\u{E0FFF}', false), 0);
}

/// Policy: private-use code points are East_Asian_Width A: 1, or 2 with
/// `ambiguous_wide`.
#[test]
fn private_use() {
    for cp in [0xE000, 0xF8FF, 0xF0000, 0xFFFFD, 0x100000, 0x10FFFD] {
        assert_eq!(width(chr(cp), false), 1, "U+{cp:04X}");
        assert_eq!(width(chr(cp), true), 2, "U+{cp:04X}");
    }
}

#[test]
fn common_wide_and_narrow() {
    assert_eq!(width('中', false), 2);
    assert_eq!(width('\u{FF21}', false), 2);
    assert_eq!(width('\u{FF61}', false), 1);
    assert_eq!(width('\u{1F600}', false), 2);
    assert_eq!(width('\u{1F1E6}', false), 2);
    assert_eq!(width('é', false), 1);
    assert_eq!(width('\u{3000}', false), 2);
    // Line and paragraph separators are not controls: 1.
    assert_eq!(width('\u{2028}', false), 1);
    assert_eq!(width('\u{2029}', false), 1);
    // Ambiguous examples.
    assert_eq!(width('\u{00A1}', false), 1);
    assert_eq!(width('\u{00A1}', true), 2);
    assert_eq!(width('\u{2500}', true), 2);
}
