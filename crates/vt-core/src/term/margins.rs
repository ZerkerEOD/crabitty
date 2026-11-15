//! Margins, tab clearing, alignment test and line attributes. Owned by
//! WP-term-b.

use super::TermState;

impl TermState {
    /// DECALN (`ESC # 8`): fill with `E`, reset margins, home.
    pub(super) fn decaln(&mut self) {}

    /// DECDHL top/bottom (`ESC # 3` / `ESC # 4`), DECSWL (`ESC # 5`), DECDWL
    /// (`ESC # 6`).
    pub(super) fn line_attr(&mut self, final_byte: u8) {
        let _ = final_byte;
    }
}

csi_stubs! {
    /// DECSTBM (`CSI Pt ; Pb r`).
    decstbm,
    /// DECSLRM when DECLRMM is set, otherwise SCOSC.
    decslrm_or_scosc,
    /// TBC (`CSI Ps g`).
    tbc,
}
