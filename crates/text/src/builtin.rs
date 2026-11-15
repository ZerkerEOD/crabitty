//! Procedurally drawn glyphs: box drawing (U+2500..U+257F), block elements
//! (U+2580..U+259F) and the Powerline separators U+E0B0..U+E0B3.
//!
//! Font glyphs for these rarely fill the cell exactly at every size and
//! scale, which leaves gaps between rows in TUIs such as htop. Drawing them
//! from the cell metrics guarantees seamless joins (our choice; disabled by
//! `font.builtin_box_drawing = false`).

/// Whether `c` is drawn procedurally when builtin drawing is enabled.
pub fn is_builtin(c: char) -> bool {
    matches!(c, '\u{2500}'..='\u{259F}' | '\u{E0B0}'..='\u{E0B3}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert!(is_builtin('─'));
        assert!(is_builtin('█'));
        assert!(is_builtin('\u{E0B0}'));
        assert!(!is_builtin('a'));
        assert!(!is_builtin('\u{25A0}'));
    }
}
