//! XTWINOPS (`CSI Ps ; Ps ; Ps t`, xterm ctlseqs). Owned by WP-osc.
//!
//! Window manipulation (move, resize, iconify, raise) is never performed.
//! Reports follow `ReportPolicy`. 22/23 push and pop the title stack.

csi_stubs! {
    /// XTWINOPS.
    xtwinops,
}
