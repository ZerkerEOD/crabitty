//! TEMPORARY SHIM (WP-CLIENT, wave 2): what the attached session needs from
//! WP-MIRROR's [`Mirror`] beyond its 26.2 stub (`new`, `apply_records`,
//! `apply_snapshot`, `page`, `provide_blob`). MIRROR writes `mirror.rs` in
//! parallel; the integration pass replaces these bodies with calls to the
//! methods it provides (the report names them):
//!
//! - the mirror engine's `Terminal::digest`, for the resume request (spec
//!   6.10). Without it a resume names no pane, so the daemon sends fresh
//!   snapshots, which is correct but transfers more;
//! - the window's `Pane` over the mirror's remote `PaneSource`, whose input
//!   goes to the link's [`InputSink`]. Without it no `PaneAdded` is posted.

use std::sync::Arc;

use hermitty_core::{Pane, Waker};

use crate::{InputSink, Mirror};

/// The mirror engine's digest (`Terminal::digest`), when known.
pub(crate) fn digest(_m: &Mirror) -> Option<u64> {
    None
}

/// The window's pane over the mirror, built once when the mirror is new.
pub(crate) fn take_pane(
    _m: &mut Mirror,
    _input: InputSink,
    _waker: Arc<dyn Waker>,
) -> Option<Box<Pane>> {
    None
}
