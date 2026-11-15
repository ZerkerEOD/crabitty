//! Erasing, insertion, deletion and scrolling. Owned by WP-term-a.

csi_stubs! {
    /// ICH (ECMA-48 8.3.64).
    ich,
    /// ED, including xterm's `CSI 3 J` (clear scrollback).
    ed,
    /// EL.
    el,
    /// IL (inside the scroll region only).
    il,
    /// DL.
    dl,
    /// DCH.
    dch,
    /// SU.
    su,
    /// SD (`CSI Pn T` with one parameter; xterm's five-parameter mouse
    /// highlight form is ignored).
    sd,
    /// ECH.
    ech,
    /// SL (`CSI Pn SP @`).
    sl,
    /// SR (`CSI Pn SP A`).
    sr,
    /// DECSED (`CSI ? Ps J`): selective erase in display.
    decsed,
    /// DECSEL (`CSI ? Ps K`): selective erase in line.
    decsel,
}
