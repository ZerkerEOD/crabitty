//! The generated test fonts committed with this crate (spec 13.2), for the
//! golden tests of other crates. Enabled by the `test-fonts` feature; never
//! part of the product. The generator is `tests/gen_fonts.rs`.
//!
//! | File | Family | Contents |
//! |---|---|---|
//! | `TestMono-Regular.ttf` | TestMono | 1000 upem, ascent 800, descent 200, advance 600; ASCII as rectangles whose height encodes the code point; U+0301; a `liga` turning `->` into one 1200-unit glyph; U+2500 |
//! | `TestMono-Bold.ttf` | TestMono Bold | ASCII, wider rectangles |
//! | `TestFallback-Regular.ttf` | TestFallback | 2048 upem; α, β, 中 (2048 wide), `A` |
//! | `TestColor-COLR.ttf` | TestColor | U+2665 COLRv0 (red lower, blue upper half); U+2600 COLRv1 (half-transparent green lower half, red-to-blue linear gradient upper half) |
//! | `TestEmoji-CBDT.ttf` | TestEmoji | U+1F600, CBDT/CBLC 16 ppem PNG: red, green, blue and half-transparent white quadrants |
//! | `TestSbix-sbix.ttf` | TestSbix | U+1F601, sbix 16 ppem PNG of orange stripes, origin 3 px below the baseline |
//! | `TestSymbols-Regular.ttf` | TestSymbols | private-use icons: U+F0E7 (one cell, 500 × 700 units), U+F0001 (a 1500 × 800 block, wider than two cells); `0` |

use std::path::PathBuf;

use crate::FaceRecord;

/// Every committed test font file name.
pub const FILES: [&str; 7] = [
    "TestMono-Regular.ttf",
    "TestMono-Bold.ttf",
    "TestFallback-Regular.ttf",
    "TestColor-COLR.ttf",
    "TestEmoji-CBDT.ttf",
    "TestSbix-sbix.ttf",
    "TestSymbols-Regular.ttf",
];

/// The directory holding the test fonts.
pub fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/fonts")
}

/// The path of one test font.
pub fn path(file: &str) -> PathBuf {
    dir().join(file)
}

/// Every test font path, in [`FILES`] order.
pub fn all() -> Vec<PathBuf> {
    FILES.iter().map(|f| path(f)).collect()
}

/// A startup-cache record for `TestMono-Regular.ttf` that
/// [`FontSystem::new`](crate::FontSystem::new) accepts when the first
/// configured family is `TestMono`: no font lookup happens.
pub fn mono_record() -> FaceRecord {
    FaceRecord::from_path(path("TestMono-Regular.ttf"), 0, "TestMono")
        .expect("the committed test font exists")
}
