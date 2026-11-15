//! C0 and C1 controls and the plain ESC functions. Owned by WP-term-a.

use super::TermState;

impl TermState {
    /// A C0 control (BEL, BS, HT, LF, VT, FF, CR, SO, SI, …) or, under
    /// `C1Policy::Execute`, a C1 control (IND, NEL, HTS, RI, SS2, SS3, …).
    /// Unknown controls are ignored.
    pub(super) fn execute_control(&mut self, control: u8) {
        let _ = control;
    }

    /// IND (`ESC D`): index.
    pub(super) fn ind(&mut self) {}

    /// NEL (`ESC E`): next line.
    pub(super) fn nel(&mut self) {}

    /// HTS (`ESC H`): set a tab stop at the cursor column.
    pub(super) fn hts(&mut self) {}

    /// RI (`ESC M`): reverse index.
    pub(super) fn ri(&mut self) {}

    /// RIS (`ESC c`): full reset. Emits `Event::Reset`.
    pub(super) fn ris(&mut self) {}

    /// VT52 mode escape (VT100 user guide, "VT52 compatible mode"):
    /// `A B C D F G H I J K Z = > <`. `ESC <` requests ANSI mode from the
    /// parser through `mode_request`.
    pub(super) fn esc_vt52(&mut self, final_byte: u8) {
        let _ = final_byte;
    }
}

csi_stubs! {
    /// DECSTR (`CSI ! p`): soft terminal reset (DEC STD 070 table).
    decstr,
}
