//! Renditions and cursor style. Owned by WP-term-b.

use super::TermState;

impl TermState {
    /// SPA (`ESC V`, ECMA-48 8.3.143): start protected area.
    pub(super) fn spa(&mut self) {}

    /// EPA (`ESC W`, ECMA-48 8.3.49): end protected area.
    pub(super) fn epa(&mut self) {}
}

csi_stubs! {
    /// SGR (ECMA-48 8.3.117; xterm ctlseqs; ITU T.416 colon forms;
    /// `4:n` underline styles; 58/59 underline colour).
    sgr,
    /// DECSCA (`CSI Ps " q`): selective-erase protection.
    decsca,
    /// DECSCUSR (`CSI Ps SP q`).
    decscusr,
}
