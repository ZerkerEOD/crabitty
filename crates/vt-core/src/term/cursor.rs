//! Cursor motion, tabulation, save and restore. Owned by WP-term-a.

use super::TermState;

impl TermState {
    /// DECSC (`ESC 7`).
    pub(super) fn decsc(&mut self) {}

    /// DECRC (`ESC 8`). With no saved state, homes the cursor and resets
    /// rendition and charsets (DEC STD 070).
    pub(super) fn decrc(&mut self) {}

    /// DECBI (`ESC 6`): back index (scrolls right at the left margin).
    pub(super) fn decbi(&mut self) {}

    /// DECFI (`ESC 9`): forward index.
    pub(super) fn decfi(&mut self) {}

    /// VT52 `ESC Y line column`.
    pub(super) fn vt52_cup(&mut self, line: u8, column: u8) {
        let _ = (line, column);
    }
}

csi_stubs! {
    /// CUU.
    cuu,
    /// CUD.
    cud,
    /// CUF.
    cuf,
    /// CUB.
    cub,
    /// CNL.
    cnl,
    /// CPL.
    cpl,
    /// CHA and HPA.
    cha,
    /// CUP and HVP.
    cup,
    /// CHT.
    cht,
    /// CBT.
    cbt,
    /// HPR.
    hpr,
    /// VPA.
    vpa,
    /// VPR.
    vpr,
    /// SCORC (`CSI u` with no private marker).
    scorc,
}
