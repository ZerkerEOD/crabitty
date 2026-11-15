//! Keyboard protocol state changes. Owned by WP-input.
//!
//! Kitty keyboard protocol (sw.kovidgoyal.net/kitty/keyboard-protocol,
//! "Progressive enhancement"): one flag stack per screen; push onto a full
//! stack evicts the oldest entry; pop with a count larger than the stack
//! empties it. xterm XTMODKEYS for modifyOtherKeys.

csi_stubs! {
    /// `CSI ? u`: reply `CSI ? flags u`.
    kitty_query,
    /// `CSI > flags u`: push.
    kitty_push,
    /// `CSI < n u`: pop n (default 1).
    kitty_pop,
    /// `CSI = flags ; mode u`: set (1), or (2), and-not (3).
    kitty_set,
    /// XTMODKEYS (`CSI > Pp ; Pv m`); only resource 4 (modifyOtherKeys) is
    /// honoured.
    xtmodkeys,
    /// `CSI > Pp n`: reset a modifier resource.
    xtmodkeys_reset,
    /// XTQMODKEYS (`CSI ? Pp m`).
    xtqmodkeys,
}
