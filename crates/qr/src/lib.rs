//! A QR code encoder (`docs/specs/supporter-services.md` 7.8): byte mode,
//! error-correction level M, versions 1 to 25, the smallest version that
//! holds the input, the mask chosen by the standard's penalty rules.
//! Written from the public descriptions of ISO/IEC 18004.
//!
//! # Ownership (spec 27)
//! WP-0 wrote [`QrMatrix`] and [`render_half_blocks`]; [`encode`] is a
//! stub answering [`QrError::NotBuilt`] until WP-QR implements it (the
//! tables live in `tables`, the placement in `matrix`, the mask choice in
//! `mask`).
//!
//! Pure Rust without cryptography: the GUI may link this crate (spec 3.5).

#![forbid(unsafe_code)]

mod encode;
mod mask;
mod matrix;
mod tables;

/// The largest version this encoder produces.
pub const MAX_VERSION: u8 = 25;

/// A square matrix of modules, `true` dark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrMatrix {
    /// Modules per side (21 + 4 × (version − 1)).
    pub size: usize,
    modules: Vec<bool>,
}

impl QrMatrix {
    /// A light matrix of `size × size` modules.
    #[must_use]
    pub fn new(size: usize) -> Self {
        Self {
            size,
            modules: vec![false; size * size],
        }
    }

    /// The module at column `x`, row `y`; light outside the matrix.
    #[must_use]
    pub fn get(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.modules[y * self.size + x]
    }

    /// Sets the module at `(x, y)`; ignored outside the matrix.
    pub fn set(&mut self, x: usize, y: usize, dark: bool) {
        if x < self.size && y < self.size {
            self.modules[y * self.size + x] = dark;
        }
    }
}

/// Why encoding failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QrError {
    /// The input does not fit version 25 at level M.
    TooLong,
    /// Not built yet (the WP-0 skeleton; WP-QR).
    NotBuilt,
}

impl std::fmt::Display for QrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLong => f.write_str("too long for a version 25 QR code at level M"),
            Self::NotBuilt => f.write_str("the QR encoder is not built yet"),
        }
    }
}

impl std::error::Error for QrError {}

/// Encodes `data` in byte mode at level M, in the smallest version of 1 to
/// 25 that holds it (7.8). Stub (WP-QR).
pub fn encode(data: &[u8]) -> Result<QrMatrix, QrError> {
    encode::encode(data)
}

/// The terminal form (7.8): two modules per character cell with upper and
/// lower half blocks, `quiet` light modules around the code. Dark modules
/// are drawn as spaces and light ones as blocks, so the code shows dark on
/// light in the outer terminal's default colours inverted; lines end with
/// `\n`. Complete.
#[must_use]
pub fn render_half_blocks(m: &QrMatrix, quiet: usize) -> String {
    let side = m.size + 2 * quiet;
    let dark = |x: usize, y: usize| x >= quiet && y >= quiet && m.get(x - quiet, y - quiet);
    let mut out = String::with_capacity(side.div_ceil(2) * (side * 3 + 1));
    for row in (0..side).step_by(2) {
        for x in 0..side {
            // Light is drawn, dark is left blank.
            let top = !dark(x, row);
            let bottom = row + 1 < side && !dark(x, row + 1);
            out.push(match (top, bottom) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            });
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_blocks_pair_rows_and_draw_the_quiet_zone_light() {
        let mut m = QrMatrix::new(2);
        m.set(0, 0, true);
        m.set(1, 1, true);
        let s = render_half_blocks(&m, 1);
        let lines: Vec<&str> = s.lines().collect();
        // 4 × 4 modules with the quiet zone: two text rows of four cells.
        assert_eq!(lines.len(), 2);
        // Rows 0 and 1: the dark module (0, 0) sits at (1, 1), a lower half.
        assert_eq!(lines[0], "\u{2588}\u{2580}\u{2588}\u{2588}");
        // Rows 2 and 3: the dark module (1, 1) sits at (2, 2), an upper half.
        assert_eq!(lines[1], "\u{2588}\u{2588}\u{2584}\u{2588}");
        assert!(!m.get(5, 5));
    }

    #[test]
    fn the_stub_says_so() {
        assert_eq!(encode(b"x"), Err(QrError::NotBuilt));
    }
}
