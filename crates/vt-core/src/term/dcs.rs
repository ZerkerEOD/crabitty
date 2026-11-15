//! Device control strings. Owned by WP-osc.
//!
//! Handlers buffer data up to `Limits::dcs_max_bytes` and act only at
//! unhook, so the parser tail can recreate any partial DCS (spec "Daemon
//! support").

use super::TermState;
use crate::parser::Dcs;

/// Which DCS handler is hooked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DcsKind {
    /// DECRQSS (`DCS $ q Pt ST`).
    Decrqss,
    /// XTGETTCAP (`DCS + q Pt ST`).
    Xtgettcap,
    /// Anything else: data is discarded.
    Ignored,
}

impl TermState {
    /// Hook: chooses the handler from the header.
    pub(super) fn dcs_start(&mut self, dcs: &Dcs<'_>) {
        let _ = dcs;
    }

    /// Data: buffered up to the cap.
    pub(super) fn dcs_data(&mut self, data: &[u8]) {
        let _ = data;
    }

    /// Unhook: acts on the buffer unless aborted.
    pub(super) fn dcs_end(&mut self, aborted: bool) {
        let _ = aborted;
        self.dcs = None;
    }
}
