//! The start-up probe of the outer terminal (spec 9.2; WP-TUIR): one write
//! of queries, a strict reply decoder, DA1 ends it, 500 ms timeout.
//!
//! WP-0 skeleton: sends nothing and finishes at once with the baseline.

use std::time::Instant;

use crate::OuterCaps;

/// The probe's timeout (spec 9.2).
pub const PROBE_TIMEOUT_MS: u64 = 500;

/// Where the probe is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeState {
    /// Waiting for more replies.
    Waiting,
    /// Finished (DA1 seen or timed out).
    Done(OuterCaps),
}

/// The probe.
#[derive(Debug)]
pub struct Probe {
    _started: Option<Instant>,
}

impl Probe {
    /// A probe started at `now`.
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            _started: Some(now),
        }
    }

    /// The bytes to write once.
    ///
    /// WP-0 skeleton: none (WP-TUIR).
    #[must_use]
    pub fn request_bytes(&self) -> Vec<u8> {
        Vec::new()
    }

    /// Feeds reply bytes (attacker-controlled: strict and capped).
    ///
    /// WP-0 skeleton: done at once with the baseline (WP-TUIR).
    pub fn feed(&mut self, bytes: &[u8], now: Instant) -> ProbeState {
        let _ = (bytes, now);
        ProbeState::Done(OuterCaps::default())
    }
}
