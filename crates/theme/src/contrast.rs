//! The contrast rule for a set of colours: which of them are hard to read
//! on the background.
//!
//! Text on the background needs [`TEXT_CONTRAST`]; palette entries 1 to 6
//! and 9 to 14 on the background need [`PALETTE_CONTRAST`]. Entries 0, 7,
//! 8 and 15 are the blacks and the whites, which sit near the background
//! by design in a dark or in a light theme, so they are not judged.

use crate::{Preview, Rgb, contrast_ratio};

/// The contrast ratio text needs on the background.
pub const TEXT_CONTRAST: f64 = 4.5;

/// The contrast ratio a judged palette entry needs on the background.
pub const PALETTE_CONTRAST: f64 = 3.0;

/// One colour that misses the contrast rule.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContrastMiss {
    /// The palette entry, or `None` for the text colour (the foreground).
    pub palette: Option<usize>,
    /// Its contrast ratio on the background.
    pub ratio: f64,
}

/// Where a set of colours misses the contrast rule: the text colour
/// first, then the palette entries in order. Empty when it passes.
///
/// `palette` holds entries 0 upwards. An entry it does not have is not
/// judged, so pass the colours in force, with the defaults filled in.
pub fn contrast_misses(foreground: Rgb, background: Rgb, palette: &[Rgb]) -> Vec<ContrastMiss> {
    let mut out = Vec::new();
    let ratio = contrast_ratio(foreground, background);
    if ratio < TEXT_CONTRAST {
        out.push(ContrastMiss {
            palette: None,
            ratio,
        });
    }
    for i in (1..=6).chain(9..=14) {
        let Some(c) = palette.get(i) else { break };
        let ratio = contrast_ratio(*c, background);
        if ratio < PALETTE_CONTRAST {
            out.push(ContrastMiss {
                palette: Some(i),
                ratio,
            });
        }
    }
    out
}

impl Preview {
    /// [`contrast_misses`] of these colours.
    pub fn contrast_misses(&self) -> Vec<ContrastMiss> {
        contrast_misses(self.foreground, self.background, &self.palette)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::XTERM_16;

    const BLACK: Rgb = Rgb(0, 0, 0);
    const WHITE: Rgb = Rgb(255, 255, 255);

    fn indexes(misses: &[ContrastMiss]) -> Vec<Option<usize>> {
        misses.iter().map(|m| m.palette).collect()
    }

    #[test]
    fn colours_that_read_well_pass() {
        let mut palette = [WHITE; 16];
        palette[0] = BLACK;
        palette[8] = Rgb(0x20, 0x20, 0x20);
        // The blacks are on the background and are not judged.
        assert!(contrast_misses(WHITE, BLACK, &palette).is_empty());
    }

    #[test]
    fn text_needs_more_than_a_palette_colour() {
        // #6a6a6a on black is 3.9 to 1: enough for a palette colour, too
        // little for text.
        let grey = Rgb(0x6a, 0x6a, 0x6a);
        let palette = [grey; 16];
        let misses = contrast_misses(grey, BLACK, &palette);
        assert_eq!(indexes(&misses), [None]);
        assert!((misses[0].ratio - 3.88).abs() < 0.01, "{}", misses[0].ratio);
    }

    #[test]
    fn misses_come_in_palette_order_with_their_ratio() {
        // xterm's colours on black: only blue (#0000ee) is under 3 to 1.
        let misses = contrast_misses(WHITE, BLACK, &XTERM_16);
        assert_eq!(indexes(&misses), [Some(4)]);
        assert!((misses[0].ratio - 2.23).abs() < 0.01, "{}", misses[0].ratio);
        // On white, the pale ones miss: every entry in order, never 0, 7,
        // 8 or 15.
        let on_white = contrast_misses(BLACK, WHITE, &XTERM_16);
        assert_eq!(
            indexes(&on_white),
            [2, 3, 6, 10, 11, 14].map(Some),
            "{on_white:?}"
        );
        // The same colour as the background is 1 to 1.
        let same = contrast_misses(BLACK, BLACK, &[]);
        assert_eq!(
            same,
            [ContrastMiss {
                palette: None,
                ratio: 1.0
            }]
        );
    }

    #[test]
    fn entries_a_short_palette_lacks_are_not_judged() {
        let misses = contrast_misses(WHITE, BLACK, &XTERM_16[..4]);
        assert!(misses.is_empty(), "{misses:?}");
        let misses = contrast_misses(WHITE, BLACK, &XTERM_16[..5]);
        assert_eq!(indexes(&misses), [Some(4)]);
    }

    #[test]
    fn a_preview_is_judged_by_its_own_colours() {
        let p = Preview {
            foreground: WHITE,
            background: BLACK,
            cursor: WHITE,
            accent: WHITE,
            selection_background: WHITE,
            palette: XTERM_16,
        };
        assert_eq!(
            p.contrast_misses(),
            contrast_misses(WHITE, BLACK, &XTERM_16)
        );
    }
}
