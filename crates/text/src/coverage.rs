//! Targeted fallback by code point (daily-driver spec 14.3, second stage).
//!
//! The first stage of a targeted search asks fontique for fallback families
//! per script. Code points without a script, above all the Private Use
//! Area where icon fonts (Nerd Fonts, Material Design icons in the
//! supplementary PUA) put their glyphs, and symbols the script fallback
//! misses, find nothing that way. This stage asks which installed faces
//! cover the code point itself:
//!
//! - Linux: fontconfig's per-face character sets ([`crate::sys::fontconfig`]),
//!   one `FcFontList` per code point.
//! - Other platforms (Windows: DirectWrite through fontique): the
//!   collection's families are scanned and each regular face's character
//!   map is consulted, at most [`MAX_SCAN_FAMILIES`] families per search.
//!
//! Candidates are ranked: families the user configured first (in their
//! order), then monospaced faces, then regular (upright, normal weight)
//! faces, then by family name and path, so the choice is deterministic.
//! The discovery thread then opens the best few and prefers one whose glyph
//! fits a cell ([`fits_one_cell`]): a Nerd Font "Mono" variant over the
//! variant with double-width icons. Results are cached per code point for
//! the process (negative results too), so another window, or a second
//! request for the same code point, never searches again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use skrifa::MetadataProvider;
use skrifa::instance::{LocationRef, Size};

use crate::loaded::{Face, is_default_ignorable};
use crate::resolve::Location;

/// A face that covers a code point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) loc: Location,
    pub(crate) family: String,
    /// Monospaced (fontconfig `spacing` mono or charcell; `post`
    /// `isFixedPitch` elsewhere).
    pub(crate) mono: bool,
    /// Normal weight and upright.
    pub(crate) regular: bool,
}

/// Candidates kept per code point after ranking.
pub(crate) const MAX_PER_CHAR: usize = 16;

/// Families a scan reads at most (platforms without fontconfig).
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(target_env = "ohos")
    ),
    allow(dead_code)
)]
pub(crate) const MAX_SCAN_FAMILIES: usize = 2048;

/// Code points remembered at most (each with at most [`MAX_PER_CHAR`]
/// candidates); beyond this the cache is cleared.
const MAX_CACHED: usize = 1024;

/// Ranked candidates per code point, with the configured families they were
/// ranked for.
type Cache = HashMap<char, (Vec<String>, Arc<[Candidate]>)>;

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The code points of `text` that need a glyph, deduplicated, in order.
pub(crate) fn needed(text: &str, out: &mut Vec<char>) {
    for c in text.chars() {
        if !is_default_ignorable(c) && !out.contains(&c) {
            out.push(c);
        }
    }
}

/// Whether `c` is a private-use code point (BMP PUA, planes 15 and 16).
pub(crate) fn is_private_use(c: char) -> bool {
    matches!(c, '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{FFFFD}' | '\u{100000}'..='\u{10FFFD}')
}

/// Sorts `cands` best first and removes duplicate locations.
pub(crate) fn rank(cands: &mut Vec<Candidate>, configured: &[String]) {
    let configured_rank = |family: &str| {
        configured
            .iter()
            .position(|f| f.eq_ignore_ascii_case(family))
            .unwrap_or(usize::MAX)
    };
    cands.sort_by(|a, b| {
        configured_rank(&a.family)
            .cmp(&configured_rank(&b.family))
            .then(b.mono.cmp(&a.mono))
            .then(b.regular.cmp(&a.regular))
            .then_with(|| a.family.cmp(&b.family))
            .then_with(|| a.loc.cmp(&b.loc))
    });
    let mut seen: Vec<Location> = Vec::with_capacity(cands.len());
    cands.retain(|c| {
        if seen.contains(&c.loc) {
            false
        } else {
            seen.push(c.loc.clone());
            true
        }
    });
}

/// Ranked candidates for each of `chars` (one list per input), from the
/// cache or the platform. `coll` is used only where fontconfig is absent.
pub(crate) fn candidates(
    chars: &[char],
    configured: &[String],
    coll: &mut fontique::Collection,
) -> Vec<Arc<[Candidate]>> {
    let mut out: Vec<Option<Arc<[Candidate]>>> = vec![None; chars.len()];
    let mut misses = Vec::new();
    if let Ok(cache) = cache().lock() {
        for (slot, c) in out.iter_mut().zip(chars) {
            match cache.get(c) {
                Some((families, list)) if families == configured => *slot = Some(list.clone()),
                _ => misses.push(*c),
            }
        }
    } else {
        misses.extend_from_slice(chars);
    }
    if !misses.is_empty() {
        let found = platform_candidates(&misses, coll);
        let mut cache = cache().lock().ok();
        for (c, mut list) in misses.into_iter().zip(found) {
            rank(&mut list, configured);
            list.truncate(MAX_PER_CHAR);
            let list: Arc<[Candidate]> = list.into();
            if let Some(cache) = cache.as_mut() {
                if cache.len() >= MAX_CACHED {
                    cache.clear();
                }
                cache.insert(c, (configured.to_vec(), list.clone()));
            }
            if let Some(i) = chars.iter().position(|x| *x == c) {
                out[i] = Some(list);
            }
        }
    }
    out.into_iter()
        .map(|l| l.unwrap_or_else(|| Arc::from(Vec::new())))
        .collect()
}

#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
fn platform_candidates(chars: &[char], _coll: &mut fontique::Collection) -> Vec<Vec<Candidate>> {
    crate::sys::fontconfig::covering(chars)
        .into_iter()
        .map(|faces| {
            faces
                .into_iter()
                .map(|f| Candidate {
                    loc: (f.path, f.index),
                    family: f.family,
                    // FC_MONO 100, FC_CHARCELL 110 (FC_DUAL 90 is not).
                    mono: f.spacing >= 100,
                    // FC_WEIGHT_REGULAR 80, FC_WEIGHT_BOOK 75, FC_WEIGHT_MEDIUM
                    // 100; FC_SLANT_ROMAN 0.
                    regular: (75..=80).contains(&f.weight) && f.slant == 0,
                })
                .collect()
        })
        .collect()
}

#[cfg(not(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
)))]
fn platform_candidates(chars: &[char], coll: &mut fontique::Collection) -> Vec<Vec<Candidate>> {
    use fontique::{FontStyle, FontWeight, FontWidth, SourceKind};
    use skrifa::raw::TableProvider;

    let mut out: Vec<Vec<Candidate>> = vec![Vec::new(); chars.len()];
    let ids: Vec<_> = coll.family_ids().take(MAX_SCAN_FAMILIES).collect();
    for id in ids {
        let Some(info) = coll.family(id) else {
            continue;
        };
        let Some(font) = info.match_font(
            FontWidth::NORMAL,
            FontStyle::Normal,
            FontWeight::NORMAL,
            false,
        ) else {
            continue;
        };
        let SourceKind::Path(path) = font.source().kind() else {
            continue;
        };
        let path = path.to_path_buf();
        let Some(blob) = font.load(None) else {
            continue;
        };
        let Some(charmap) = font.charmap_index().charmap(blob.as_ref()) else {
            continue;
        };
        let mut mono = None;
        for (slot, &c) in out.iter_mut().zip(chars) {
            if charmap.map(c).is_none() {
                continue;
            }
            let mono = *mono.get_or_insert_with(|| {
                skrifa::FontRef::from_index(blob.as_ref(), font.index())
                    .ok()
                    .and_then(|f| f.post().ok())
                    .is_some_and(|p| p.is_fixed_pitch() != 0)
            });
            slot.push(Candidate {
                loc: (path.clone(), font.index()),
                family: info.name().to_string(),
                mono,
                regular: font.weight() == FontWeight::NORMAL
                    && matches!(font.style(), FontStyle::Normal),
            });
        }
    }
    out
}

/// Whether `face` draws `c` within one cell: the glyph's ink lies within
/// a little more than the advance of the face's own `0` (or, without one,
/// 0.7 em). Nerd Font "Mono" variants pass; the plain variants, whose icons
/// overhang their one-cell advance, do not.
pub(crate) fn fits_one_cell(face: &Face, c: char) -> bool {
    let font = face.font_ref();
    let metrics = font.glyph_metrics(Size::unscaled(), LocationRef::default());
    let Some(glyph) = face.glyph(c) else {
        return false;
    };
    let cell = face
        .glyph('0')
        .and_then(|g| metrics.advance_width(g))
        .unwrap_or(f32::from(face.upem) * 0.7);
    let slack = cell * 0.05;
    match metrics.bounds(glyph) {
        Some(b) => b.x_min >= -slack && b.x_max <= cell + slack,
        // No outline bounds (bitmap glyphs): judge by the advance.
        None => metrics
            .advance_width(glyph)
            .is_some_and(|a| a <= cell + slack),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn cand(family: &str, path: &str, mono: bool, regular: bool) -> Candidate {
        Candidate {
            loc: (PathBuf::from(path), 0),
            family: family.into(),
            mono,
            regular,
        }
    }

    #[test]
    fn configured_then_mono_then_regular_then_name() {
        let mut c = vec![
            cand("Zeta Sans", "/f/z.ttf", false, true),
            cand("Beta Mono", "/f/b-bold.ttf", true, false),
            cand("Alpha Mono", "/f/a.ttf", true, true),
            cand("Picked", "/f/p.ttf", false, false),
            cand("Beta Mono", "/f/b.ttf", true, true),
            cand("Alpha Mono", "/f/a.ttf", true, true),
        ];
        rank(&mut c, &["Primary".into(), "picked".into()]);
        let order: Vec<_> = c.iter().map(|c| c.loc.0.to_str().unwrap()).collect();
        assert_eq!(
            order,
            [
                "/f/p.ttf",
                "/f/a.ttf",
                "/f/b.ttf",
                "/f/b-bold.ttf",
                "/f/z.ttf"
            ],
            "configured first (case-insensitive), then mono, regular, name; duplicates removed"
        );
    }

    #[test]
    fn private_use_ranges() {
        for c in [
            '\u{E000}',
            '\u{E0B0}',
            '\u{F8FF}',
            '\u{F0001}',
            '\u{FFFFD}',
            '\u{10FFFD}',
        ] {
            assert!(is_private_use(c), "{c:?}");
        }
        for c in ['\u{D7FF}', '\u{F900}', '\u{EFFFF}', 'a', '\u{25C4}'] {
            assert!(!is_private_use(c), "{c:?}");
        }
    }

    #[test]
    fn needed_skips_ignorables_and_duplicates() {
        let mut v = Vec::new();
        needed("\u{F0E7}\u{FE0F}\u{F0E7}a", &mut v);
        assert_eq!(v, ['\u{F0E7}', 'a']);
    }
}
