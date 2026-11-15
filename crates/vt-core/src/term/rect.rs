//! VT400 rectangular area operations (VT510 programmer reference). Owned by
//! WP-term-b. All rectangles are clamped to the screen (and to the origin
//! region under DECOM).

csi_stubs! {
    /// DECCARA: change attributes in rectangle.
    deccara,
    /// DECRARA: reverse attributes in rectangle.
    decrara,
    /// DECCRA: copy rectangle (single page only).
    deccra,
    /// DECFRA: fill rectangle.
    decfra,
    /// DECERA: erase rectangle.
    decera,
    /// DECSERA: selective erase rectangle.
    decsera,
    /// DECSACE: attribute change extent.
    decsace,
    /// DECIC: insert columns.
    decic,
    /// DECDC: delete columns.
    decdc,
}
