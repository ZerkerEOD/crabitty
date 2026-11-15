//! Character sets (ECMA-35 designation and invocation as used by DEC).
//! Owned by WP-term-b.

use super::TermState;

impl TermState {
    /// SCS: designates a set into a G-set from `ESC I [I] F`.
    pub(super) fn designate(&mut self, intermediates: &[u8], final_byte: u8) {
        let _ = (intermediates, final_byte);
    }

    /// SS2 / SS3: single shift for the next printed character.
    pub(super) fn single_shift(&mut self, g: u8) {
        let _ = g;
    }

    /// LS0..LS3 (`gr` false) and LS1R..LS3R (`gr` true). SI and SO arrive
    /// through `execute_control` and call this too.
    pub(super) fn locking_shift(&mut self, g: u8, gr: bool) {
        let _ = (g, gr);
    }
}
