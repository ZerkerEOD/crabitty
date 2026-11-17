//! Fuzz target bodies for the VT engine (spec `docs/specs/vt-core.md`
//! section 7).
//!
//! Each target is a plain `fn(&[u8])` that panics on a violated invariant.
//! The libFuzzer binaries in `../fuzz_targets/` call these functions, and
//! `tests/replay.rs` runs every committed seed and regression input through
//! them on stable Rust, so normal CI catches regressions without nightly.
//!
//! Everything goes through the public API of the vt-core crate. Where the
//! spec names a crate-internal seam (the OSC handlers, `grid/ops.rs`), the
//! target drives it with the control sequences that reach it.

#![forbid(unsafe_code)]

pub mod check;
pub mod graphics;
pub mod grid_ops;
pub mod history_prepend;
pub mod input;
pub mod osc;
pub mod parser;
pub mod reader;
pub mod reflow;
pub mod restore;
pub mod restore_display;
pub mod split;
pub mod terminal;

/// A fuzz target body.
pub type Target = fn(&[u8]);

/// Every target, by the name of its libFuzzer binary and its directories
/// under `seeds/` and `regressions/`.
pub const TARGETS: &[(&str, Target)] = &[
    ("parser", parser::run),
    ("split", split::run),
    ("terminal", terminal::run),
    ("osc", osc::run),
    ("grid_ops", grid_ops::run),
    ("reflow", reflow::run),
    ("restore", restore::run),
    ("input", input::run),
    ("graphics", graphics::run),
    ("history_prepend", history_prepend::run),
    ("restore_display", restore_display::run),
];

/// Runs the named target; `false` if no such target.
pub fn run(name: &str, data: &[u8]) -> bool {
    match TARGETS.iter().find(|(n, _)| *n == name) {
        Some((_, f)) => {
            f(data);
            true
        }
        None => false,
    }
}
