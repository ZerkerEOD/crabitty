//! Printing. Owned by WP-term-a.
//!
//! Spec "ASCII fast path" and "Grapheme clusters": printable ASCII arrives in
//! runs and is written row-chunk by row-chunk with the cached pen style id;
//! everything else goes through width lookup, grapheme joining and charset
//! mapping.

use super::TermState;

impl TermState {
    /// Prints one character: charset mapping (GL/GR, single shift), grapheme
    /// joining, width, auto-wrap (DECAWM, DEC last-column flag), insert mode
    /// (IRM), protected and hyperlink flags from the pen.
    pub(super) fn print_char(&mut self, c: char) {
        let _ = c;
    }

    /// Prints a run of printable ASCII (the throughput fast path). Must
    /// produce exactly the state `print_char` would for each byte.
    pub(super) fn print_ascii_run(&mut self, bytes: &[u8]) {
        let _ = bytes;
    }
}

csi_stubs! {
    /// REP (`CSI Pn b`, ECMA-48 8.3.103): repeat the last printed graphic
    /// character; the count is clamped to the cells left on the screen.
    rep,
}
