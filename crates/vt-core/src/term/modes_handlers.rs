//! Mode setting and its side effects. Owned by WP-term-b.

use super::TermState;

impl TermState {
    /// DECKPAM (`ESC =`): sets mode 66.
    pub(super) fn deckpam(&mut self) {}

    /// DECKPNM (`ESC >`): resets mode 66.
    pub(super) fn deckpnm(&mut self) {}
}

csi_stubs! {
    /// SM (`CSI Pm h`).
    sm,
    /// RM (`CSI Pm l`).
    rm,
    /// DECSET (`CSI ? Pm h`), including screen switches 47/1047/1048/1049,
    /// DECCOLM with mode 40, DECANM reset (VT52), 2026 events.
    decset,
    /// DECRST (`CSI ? Pm l`).
    decrst,
    /// XTSAVE (`CSI ? Pm s`).
    xtsave,
    /// XTRESTORE (`CSI ? Pm r`).
    xtrestore,
    /// DECSCL (`CSI Pl ; Pc " p`): conformance level; soft reset per DEC STD
    /// 070, 7/8-bit reply controls.
    decscl,
}
