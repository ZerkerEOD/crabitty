//! Fuzz target bodies, shared by the cargo-fuzz binaries in `fuzz/` and
//! the crate's stable replay test over `fuzz/seeds/` and
//! `fuzz/regressions/`. Each body must never panic on any input.

use crate::command::{MAX_OUTPUT, clean as clean_text};

/// [`crate::command::clean`] over any bytes (read as UTF-8 with broken
/// sequences replaced, as the runner reads output): the result holds no
/// control character (ESC among them), no bidirectional formatting
/// character, is at most [`MAX_OUTPUT`] bytes, and cleaning it again
/// changes nothing.
pub fn clean(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let out = clean_text(&text);
    assert!(out.len() <= MAX_OUTPUT, "{} bytes", out.len());
    for c in out.chars() {
        assert!(!c.is_control(), "control character {c:?}");
        assert!(
            !matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{2028}'
                    | '\u{2029}'
            ),
            "bidirectional or line control {c:?}"
        );
    }
    assert_eq!(clean_text(&out), out, "not idempotent");
}
