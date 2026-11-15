//! Byte stream to actions: UTF-8 decoding and the DEC-compatible escape
//! sequence state machine.
//!
//! Design (spec `docs/specs/vt-core.md`, "Parser"):
//! - UTF-8 is decoded **before** the state machine. Invalid or truncated
//!   sequences become U+FFFD per the Unicode Standard, chapter 3, "U+FFFD
//!   Substitution of Maximal Subparts". A raw 0x80..=0x9F byte is invalid
//!   UTF-8, never a C1 control.
//! - States follow vt100.net/emu/dec_ansi_parser: ground, escape,
//!   escape intermediate, CSI entry/param/intermediate/ignore, DCS
//!   entry/param/intermediate/passthrough/ignore, OSC string, and
//!   SOS/PM/APC string. CAN and SUB abort to ground from anywhere; ESC
//!   restarts.
//! - In ground, runs of printable ASCII are found by a word-at-a-time scan and
//!   delivered through [`Perform::print_ascii`] (the throughput fast path).
//! - Every buffer is bounded by [`Limits`]; overflow discards the sequence.
//! - No allocation happens per byte; the OSC and string buffers grow lazily up
//!   to their caps and shrink back after a payload above 64 KiB.

mod perform;

pub use perform::{Csi, Dcs, Osc, Params, Perform, StringKind, Terminator};

use crate::config::{C1Policy, Limits};

/// Which grammar the parser follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ParserMode {
    /// ECMA-48 / ANSI sequences. Default.
    #[default]
    Ansi,
    /// VT52 compatibility mode (DECANM reset; DEC private mode 2). `ESC <`
    /// returns to ANSI mode; the executor switches the parser.
    Vt52,
}

/// The bytes the parser has consumed since it last entered the ground state,
/// minus C0 controls it executed in place (spec "Daemon support").
///
/// Feeding `bytes` to a fresh parser at ground, attached to an executor in the
/// same state, reproduces this parser's state exactly; then, if `discarding`
/// is set, the restored parser must be told with
/// [`Parser::restore_tail`] that the current string already overflowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParserTail<'a> {
    /// Raw pending bytes, including a partial UTF-8 sequence.
    pub bytes: &'a [u8],
    /// The current string sequence already exceeded its cap and is being
    /// skipped up to its terminator. `bytes` then holds only its introducer.
    pub discarding: bool,
}

/// The escape-sequence parser. Owns no terminal state.
#[derive(Clone, Debug)]
pub struct Parser {
    mode: ParserMode,
    c1: C1Policy,
    osc_max: usize,
    apc_max: usize,
    params: Params,
    tail: Vec<u8>,
    discarding: bool,
}

impl Parser {
    /// A parser at ground with the given caps and C1 policy.
    pub fn new(limits: &Limits, c1: C1Policy) -> Self {
        Self {
            mode: ParserMode::Ansi,
            c1,
            osc_max: limits.osc_max_bytes,
            apc_max: limits.apc_max_bytes,
            params: Params::new(),
            tail: Vec::new(),
            discarding: false,
        }
    }

    /// Consumes `bytes`, calling `performer` for every action. Accepts any
    /// input, split anywhere; never panics.
    pub fn advance<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        // Stub (WP-parser): bytes are consumed without effect.
        let _ = (performer, bytes, self.osc_max, self.apc_max, &self.params);
    }

    /// Whether the parser is in ground with no partial UTF-8 pending.
    pub fn at_ground(&self) -> bool {
        self.tail.is_empty() && !self.discarding
    }

    /// Returns to ground immediately, dropping any partial sequence (used by
    /// RIS issued out of band). Mode and policy are kept.
    pub fn reset(&mut self) {
        self.tail.clear();
        self.discarding = false;
        self.params = Params::new();
    }

    /// Current grammar.
    pub fn mode(&self) -> ParserMode {
        self.mode
    }

    /// Switches grammar. Takes effect for the next byte.
    pub fn set_mode(&mut self, mode: ParserMode) {
        self.mode = mode;
    }

    /// C1 policy in force.
    pub fn c1_policy(&self) -> C1Policy {
        self.c1
    }

    /// The pending tail, for snapshots.
    pub fn tail(&self) -> ParserTail<'_> {
        ParserTail {
            bytes: &self.tail,
            discarding: self.discarding,
        }
    }

    /// Restores a tail exported by [`Parser::tail`] into a parser at ground:
    /// feeds `tail.bytes`, then marks the current string as overflowed if
    /// `tail.discarding`. No dispatch can complete while replaying a tail.
    pub fn restore_tail<P: Perform>(&mut self, performer: &mut P, tail: ParserTail<'_>) {
        self.advance(performer, tail.bytes);
        self.discarding = tail.discarding;
    }
}
