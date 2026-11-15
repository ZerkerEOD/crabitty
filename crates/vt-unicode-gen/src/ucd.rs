//! Parsing of the UCD text formats (UAX #44 section 4.2) into one property
//! record per code point.

use crate::BoxError;

/// Number of code points, U+0000..=U+10FFFF.
pub const CODE_POINTS: usize = 0x11_0000;

/// General_Category values the width policy needs to tell apart (UAX #44
/// table 12). Everything else is `Other`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Gc {
    /// Any category the policy does not single out.
    #[default]
    Other,
    /// Cc, control.
    Cc,
    /// Cf, format.
    Cf,
    /// Mn, nonspacing mark.
    Mn,
    /// Me, enclosing mark.
    Me,
    /// Cn, unassigned.
    Cn,
}

/// East_Asian_Width (UAX #11 section 4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Eaw {
    /// N, neutral (the default for unlisted code points).
    #[default]
    N,
    /// Na, narrow.
    Na,
    /// H, halfwidth.
    H,
    /// A, ambiguous.
    A,
    /// W, wide.
    W,
    /// F, fullwidth.
    F,
}

/// Grapheme_Cluster_Break values (UAX #29 table 2). The numeric values are
/// the ones vt-core's tables use; 0 is reserved for "start of text".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Gcb {
    /// Any (`Other` in the data file).
    #[default]
    Other = 1,
    /// CR.
    Cr = 2,
    /// LF.
    Lf = 3,
    /// Control.
    Control = 4,
    /// Extend.
    Extend = 5,
    /// ZWJ.
    Zwj = 6,
    /// Regional_Indicator.
    Ri = 7,
    /// Prepend.
    Prepend = 8,
    /// SpacingMark.
    SpacingMark = 9,
    /// L.
    L = 10,
    /// V.
    V = 11,
    /// T.
    T = 12,
    /// LV.
    Lv = 13,
    /// LVT.
    Lvt = 14,
}

impl Gcb {
    /// All values with their data-file names and the constant names emitted
    /// into the generated table module.
    pub const ALL: [(Gcb, &'static str, &'static str); 14] = [
        (Gcb::Other, "Other", "GCB_OTHER"),
        (Gcb::Cr, "CR", "GCB_CR"),
        (Gcb::Lf, "LF", "GCB_LF"),
        (Gcb::Control, "Control", "GCB_CONTROL"),
        (Gcb::Extend, "Extend", "GCB_EXTEND"),
        (Gcb::Zwj, "ZWJ", "GCB_ZWJ"),
        (Gcb::Ri, "Regional_Indicator", "GCB_RI"),
        (Gcb::Prepend, "Prepend", "GCB_PREPEND"),
        (Gcb::SpacingMark, "SpacingMark", "GCB_SPACING_MARK"),
        (Gcb::L, "L", "GCB_L"),
        (Gcb::V, "V", "GCB_V"),
        (Gcb::T, "T", "GCB_T"),
        (Gcb::Lv, "LV", "GCB_LV"),
        (Gcb::Lvt, "LVT", "GCB_LVT"),
    ];
}

/// Indic_Conjunct_Break (UAX #44, DerivedCoreProperties.txt).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum InCb {
    /// None.
    #[default]
    None = 0,
    /// Linker.
    Linker = 1,
    /// Consonant.
    Consonant = 2,
    /// Extend.
    Extend = 3,
}

/// Every property the generator reads, for one code point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Props {
    /// General_Category, reduced.
    pub gc: Gc,
    /// East_Asian_Width.
    pub eaw: Eaw,
    /// Grapheme_Cluster_Break.
    pub gcb: Gcb,
    /// Indic_Conjunct_Break.
    pub incb: InCb,
    /// Default_Ignorable_Code_Point.
    pub default_ignorable: bool,
    /// Emoji (UTS #51 ED-3).
    pub emoji: bool,
    /// Emoji_Presentation.
    pub emoji_presentation: bool,
    /// Extended_Pictographic.
    pub extended_pictographic: bool,
    /// Emoji_Modifier (vt-core assumes exactly U+1F3FB..=U+1F3FF).
    pub emoji_modifier: bool,
}

/// The raw texts of the input files.
pub struct Sources<'a> {
    /// `EastAsianWidth.txt`.
    pub east_asian_width: &'a str,
    /// `extracted/DerivedGeneralCategory.txt`.
    pub general_category: &'a str,
    /// `DerivedCoreProperties.txt`.
    pub core_properties: &'a str,
    /// `auxiliary/GraphemeBreakProperty.txt`.
    pub grapheme_break: &'a str,
    /// `emoji/emoji-data.txt`.
    pub emoji_data: &'a str,
}

fn parse_cp(s: &str) -> Result<u32, BoxError> {
    let v = u32::from_str_radix(s.trim(), 16).map_err(|e| format!("bad code point {s:?}: {e}"))?;
    if v as usize >= CODE_POINTS {
        return Err(format!("code point {s:?} out of range").into());
    }
    Ok(v)
}

/// Parses `XXXX` or `XXXX..YYYY`.
pub fn parse_range(s: &str) -> Result<(u32, u32), BoxError> {
    let (lo, hi) = match s.split_once("..") {
        Some((a, b)) => (parse_cp(a)?, parse_cp(b)?),
        None => {
            let v = parse_cp(s)?;
            (v, v)
        }
    };
    if lo > hi {
        return Err(format!("reversed range {s:?}").into());
    }
    Ok((lo, hi))
}

/// Calls `f(lo, hi, fields)` for every data line (comments stripped, fields
/// after the range trimmed).
pub fn for_each_line(
    text: &str,
    mut f: impl FnMut(u32, u32, &[&str]) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    for (n, line) in text.lines().enumerate() {
        let data = line.split('#').next().unwrap_or("").trim();
        if data.is_empty() {
            continue;
        }
        let fields: Vec<&str> = data.split(';').map(str::trim).collect();
        let Some((range, rest)) = fields.split_first() else {
            continue;
        };
        let (lo, hi) = parse_range(range).map_err(|e| format!("line {}: {e}", n + 1))?;
        f(lo, hi, rest).map_err(|e| format!("line {}: {e}", n + 1))?;
    }
    Ok(())
}

fn set(props: &mut [Props], lo: u32, hi: u32, mut f: impl FnMut(&mut Props)) {
    for p in &mut props[lo as usize..=hi as usize] {
        f(p);
    }
}

/// Builds the per-code-point property records.
pub fn parse(src: &Sources<'_>) -> Result<Vec<Props>, BoxError> {
    let mut props = vec![Props::default(); CODE_POINTS];

    // General_Category. Unlisted code points are Cn (UAX #44 section 5.7.1).
    set(&mut props, 0, 0x10_FFFF, |p| p.gc = Gc::Cn);
    for_each_line(src.general_category, |lo, hi, f| {
        let gc = match f.first().copied() {
            Some("Cc") => Gc::Cc,
            Some("Cf") => Gc::Cf,
            Some("Mn") => Gc::Mn,
            Some("Me") => Gc::Me,
            Some("Cn") => Gc::Cn,
            Some(_) => Gc::Other,
            None => return Err("missing General_Category".into()),
        };
        set(&mut props, lo, hi, |p| p.gc = gc);
        Ok(())
    })?;

    // East_Asian_Width. Defaults from the file header and UAX #11 section
    // 4.2: N everywhere, W for the unassigned code points of the CJK blocks
    // and of planes 2 and 3. Explicit lines override.
    for (lo, hi) in [
        (0x3400, 0x4DBF),
        (0x4E00, 0x9FFF),
        (0xF900, 0xFAFF),
        (0x2_0000, 0x2_FFFD),
        (0x3_0000, 0x3_FFFD),
    ] {
        set(&mut props, lo, hi, |p| {
            if p.gc == Gc::Cn {
                p.eaw = Eaw::W;
            }
        });
    }
    for_each_line(src.east_asian_width, |lo, hi, f| {
        let eaw = match f.first().copied() {
            Some("N") => Eaw::N,
            Some("Na") => Eaw::Na,
            Some("H") => Eaw::H,
            Some("A") => Eaw::A,
            Some("W") => Eaw::W,
            Some("F") => Eaw::F,
            other => return Err(format!("unknown East_Asian_Width {other:?}").into()),
        };
        set(&mut props, lo, hi, |p| p.eaw = eaw);
        Ok(())
    })?;

    // Grapheme_Cluster_Break; unlisted code points are Other (@missing line).
    for_each_line(src.grapheme_break, |lo, hi, f| {
        let name = f.first().copied().unwrap_or("");
        let gcb = Gcb::ALL
            .iter()
            .find(|(_, n, _)| *n == name)
            .map(|(g, _, _)| *g)
            .ok_or_else(|| format!("unknown Grapheme_Cluster_Break {name:?}"))?;
        set(&mut props, lo, hi, |p| p.gcb = gcb);
        Ok(())
    })?;

    // DerivedCoreProperties: Default_Ignorable_Code_Point and InCB.
    for_each_line(src.core_properties, |lo, hi, f| {
        match f {
            ["Default_Ignorable_Code_Point"] => {
                set(&mut props, lo, hi, |p| p.default_ignorable = true)
            }
            ["InCB", value] => {
                let v = match *value {
                    "Linker" => InCb::Linker,
                    "Consonant" => InCb::Consonant,
                    "Extend" => InCb::Extend,
                    other => return Err(format!("unknown InCB {other:?}").into()),
                };
                set(&mut props, lo, hi, |p| p.incb = v);
            }
            _ => {}
        }
        Ok(())
    })?;

    // UTS #51 emoji properties.
    for_each_line(src.emoji_data, |lo, hi, f| {
        match f.first().copied() {
            Some("Emoji") => set(&mut props, lo, hi, |p| p.emoji = true),
            Some("Emoji_Modifier") => set(&mut props, lo, hi, |p| p.emoji_modifier = true),
            Some("Emoji_Presentation") => set(&mut props, lo, hi, |p| p.emoji_presentation = true),
            Some("Extended_Pictographic") => {
                set(&mut props, lo, hi, |p| p.extended_pictographic = true);
            }
            _ => {}
        }
        Ok(())
    })?;

    sanity(&props)?;
    Ok(props)
}

/// Fails loudly if the data does not look like what the policy assumes, so a
/// future Unicode version cannot silently change the meaning of a table.
fn sanity(props: &[Props]) -> Result<(), BoxError> {
    let get = |cp: u32| props[cp as usize];
    let checks: [(&str, bool); 9] = [
        ("U+0041 is EAW Na", get(0x41).eaw == Eaw::Na),
        ("U+4E00 is EAW W", get(0x4E00).eaw == Eaw::W),
        (
            "U+0300 is Mn and Extend",
            get(0x300).gc == Gc::Mn && get(0x300).gcb == Gcb::Extend,
        ),
        ("U+200D is ZWJ", get(0x200D).gcb == Gcb::Zwj),
        ("U+1F1E6 is Regional_Indicator", get(0x1F1E6).gcb == Gcb::Ri),
        ("U+094D is InCB Linker", get(0x94D).incb == InCb::Linker),
        (
            "U+1F600 is Emoji_Presentation",
            get(0x1F600).emoji_presentation,
        ),
        (
            "U+00A9 is Extended_Pictographic",
            get(0xA9).extended_pictographic,
        ),
        ("U+FE0F is Default_Ignorable", get(0xFE0F).default_ignorable),
    ];
    let modifiers_fixed = props
        .iter()
        .enumerate()
        .all(|(cp, p)| p.emoji_modifier == (0x1F3FB..=0x1F3FF).contains(&cp));
    for (what, ok) in checks.into_iter().chain([(
        "Emoji_Modifier is exactly U+1F3FB..U+1F3FF",
        modifiers_fixed,
    )]) {
        if !ok {
            return Err(format!("UCD sanity check failed: {what}").into());
        }
    }
    Ok(())
}
