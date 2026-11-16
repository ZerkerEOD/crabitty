//! Decoding the outer terminal's input (spec 9.4, 9.5; WP-TUIR): Kitty
//! keyboard or legacy sequences with a 25 ms escape timeout, SGR or X10
//! mouse, bracketed paste, focus events. Outer input is attacker-
//! controlled in the sense of being untrusted bytes: strict and capped.
//!
//! WP-0 skeleton: decodes nothing.

use std::time::Instant;

use hermitty_vt_core::input::{KeyEvent, MouseEvent};

/// The legacy escape timeout (spec 9.2's table).
pub const ESCAPE_TIMEOUT_MS: u64 = 25;

/// One decoded input event.
#[derive(Clone, Debug, PartialEq)]
pub enum OuterInput {
    /// A key.
    Key(KeyEvent),
    /// A mouse event in outer-screen cells.
    Mouse(MouseEvent),
    /// A bracketed paste (at most 64 KiB per event; longer pastes arrive
    /// in several).
    Paste(String),
    /// The outer terminal gained or lost focus.
    Focus(bool),
    /// A late probe reply or an unknown sequence (ignored, counted).
    Unknown,
}

/// The decoder.
#[derive(Debug, Default)]
pub struct InputDecoder {
    _skeleton: (),
}

impl InputDecoder {
    /// Feeds bytes read from the outer terminal.
    ///
    /// WP-0 skeleton: nothing (WP-TUIR).
    pub fn feed(&mut self, bytes: &[u8], now: Instant) -> Vec<OuterInput> {
        let _ = (bytes, now);
        Vec::new()
    }

    /// Events due after the escape timeout.
    ///
    /// WP-0 skeleton: nothing (WP-TUIR).
    pub fn timeout(&mut self, now: Instant) -> Vec<OuterInput> {
        let _ = now;
        Vec::new()
    }
}
