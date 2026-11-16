//! The minimal-update encoder (spec 9.1; WP-TUIR): cursor moves, SGR
//! changes and text for changed cells, explicit `CUP` after any cluster
//! whose width the outer terminal might count differently, wrapped in
//! synchronised output when supported. Mode set-up and restore sequences
//! for entering and leaving the alternate screen live here too.
//!
//! WP-0 skeleton: no sequences yet.

use crate::OuterCaps;

/// Appends the sequences that set the outer terminal up for the client
/// (alternate screen, mouse, paste, focus, keyboard flags).
///
/// WP-0 skeleton: nothing (WP-TUIR).
pub fn enter(caps: &OuterCaps, out: &mut Vec<u8>) {
    let _ = (caps, out);
}

/// Appends the sequences that restore the outer terminal (on detach, exit,
/// panic and fatal signals).
///
/// WP-0 skeleton: nothing (WP-TUIR).
pub fn leave(caps: &OuterCaps, out: &mut Vec<u8>) {
    let _ = (caps, out);
}
