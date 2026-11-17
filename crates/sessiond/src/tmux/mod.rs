//! tmux through control mode (spec 11; ADR 0107 as amended).
//!
//! Owner: WP-TMUXI (spec 26.3).
//!
//! - [`engine`]: one tmux session as a pure state machine (tmux bytes in,
//!   command lines and events out). Shared with the GUI's link in
//!   `hermitty-session-client` (`src/tmux.rs` includes this file), so both
//!   placements of spec 11.1 map tmux the same way.
//! - [`facts`]: the twelve behaviours of tmux this relies on that were
//!   never checked against a real tmux (spec 11.2), each in one named place
//!   with a test.
//! - [`fake`]: a scripted control-mode server written from the manual, for
//!   tests of both placements.
//! - [`adopt`]: the daemon's adoption of local tmux sessions (11.1
//!   placement 2): `tmux -C attach` run locally, its panes as daemon panes
//!   fed from `%output`, the tmux pane to daemon pane mapping `hook-env`
//!   needs (17.6).
//!
//! Every command sent to tmux is built by `hermitty_tmux_cc::Commands` from
//! ids and validated values (threat model B10, checklist item 15).

use hermitty_tmux_cc as cc;

pub mod adopt;
pub mod engine;
pub mod facts;
#[doc(hidden)]
pub mod fake;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod adopt_tests;
