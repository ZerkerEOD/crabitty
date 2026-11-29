//! The action interface between the parser and its consumer.
//!
//! The parser turns bytes into calls on a [`Perform`] implementation, in the
//! style of the state machine in "A parser for DEC's ANSI-compatible video
//! terminals" (vt100.net/emu/dec_ansi_parser): print, execute, and one
//! dispatch per completed escape, control or string sequence. Every borrowed
//! argument is valid only for the duration of the call.

use crate::config::MAX_PARAMS;

/// Numeric parameters of a CSI or DCS sequence, with ECMA-48 sub-parameters.
///
/// ECMA-48 section 5.4.2: parameters are separated by `;` (0x3B); a parameter
/// may be divided into sub-strings by `:` (0x3A), used by SGR 4 and 38/48/58
/// (ITU T.416 colour forms). At most [`MAX_PARAMS`] values are kept, counting
/// sub-parameters; values saturate at
/// [`MAX_PARAM_VALUE`](crate::config::MAX_PARAM_VALUE).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Params {
    values: [u16; MAX_PARAMS],
    /// Bit `i` set: value `i` had digits (was not empty).
    present: u32,
    /// Bit `i` set: value `i` was introduced by `:` (a sub-parameter of the
    /// preceding value).
    sub: u32,
    len: u8,
}

impl Params {
    /// An empty parameter list.
    pub const fn new() -> Self {
        Self {
            values: [0; MAX_PARAMS],
            present: 0,
            sub: 0,
            len: 0,
        }
    }

    /// Builds a list from `(value, is_sub_parameter)` pairs; `None` is an
    /// empty parameter. Extra entries beyond [`MAX_PARAMS`] are dropped. For
    /// tests and for the executor's own replies.
    pub fn from_parts(parts: &[(Option<u16>, bool)]) -> Self {
        let mut p = Self::new();
        for (i, (v, sub)) in parts.iter().take(MAX_PARAMS).enumerate() {
            if let Some(v) = v {
                p.values[i] = *v;
                p.present |= 1 << i;
            }
            if *sub && i > 0 {
                p.sub |= 1 << i;
            }
            p.len = (i + 1) as u8;
        }
        p
    }

    /// Starts a new value (empty until a digit arrives). `sub` marks it as a
    /// sub-parameter (introduced by `:`). Returns false, changing nothing,
    /// when [`MAX_PARAMS`] values already exist.
    pub(super) fn open(&mut self, sub: bool) -> bool {
        let i = usize::from(self.len);
        let Some(slot) = self.values.get_mut(i) else {
            return false;
        };
        *slot = 0;
        let bit = 1u32 << i;
        self.present &= !bit;
        if sub && i > 0 {
            self.sub |= bit;
        } else {
            self.sub &= !bit;
        }
        self.len += 1;
        true
    }

    /// Appends a decimal digit to the last value, saturating at
    /// [`MAX_PARAM_VALUE`](crate::config::MAX_PARAM_VALUE). Returns whether
    /// the list changed (a digit after saturation, or a leading zero after a
    /// zero, changes nothing).
    pub(super) fn push_digit(&mut self, digit: u8) -> bool {
        let Some(i) = usize::from(self.len).checked_sub(1) else {
            return false;
        };
        let Some(v) = self.values.get_mut(i) else {
            return false;
        };
        let bit = 1u32 << i;
        // MAX_PARAM_VALUE is u16::MAX, so u16 saturation is the clamp.
        const _: () = assert!(crate::config::MAX_PARAM_VALUE == u16::MAX);
        let new = v.saturating_mul(10).saturating_add(u16::from(digit));
        let changed = new != *v || self.present & bit == 0;
        *v = new;
        self.present |= bit;
        changed
    }

    /// Number of values, sub-parameters included.
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    /// No parameters at all.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Value `i`, or `None` if it was empty or does not exist.
    pub fn get(&self, i: usize) -> Option<u16> {
        (i < self.len() && self.present & (1 << i) != 0).then(|| self.values[i])
    }

    /// Value `i`, with `default` substituted when it is empty, missing or 0.
    /// Most ECMA-48 and DEC functions treat 0 like the default (for example
    /// CUU, CUP, ICH); handlers for which 0 is meaningful use [`Params::get`].
    pub fn nonzero_or(&self, i: usize, default: u16) -> u16 {
        match self.get(i) {
            Some(0) | None => default,
            Some(v) => v,
        }
    }

    /// Whether value `i` is a sub-parameter (introduced by `:`).
    pub fn is_sub(&self, i: usize) -> bool {
        i < self.len() && self.sub & (1 << i) != 0
    }

    /// Iterates over parameter groups: each item is the index of a top-level
    /// parameter and the slice holding it followed by its sub-parameters.
    /// Empty values read as 0 inside the slice; use [`Params::get`] with the
    /// returned index plus offset when emptiness matters.
    pub fn groups(&self) -> impl Iterator<Item = (usize, &[u16])> + '_ {
        let len = self.len();
        let mut start = 0;
        std::iter::from_fn(move || {
            if start >= len {
                return None;
            }
            let mut end = start + 1;
            while end < len && self.is_sub(end) {
                end += 1;
            }
            let item = (start, &self.values[start..end]);
            start = end;
            Some(item)
        })
    }
}

/// How a control string was terminated. Replies to a query use the same
/// terminator as the query (xterm ctlseqs, "Operating System Commands").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Terminator {
    /// String Terminator: `ESC \` (or U+009C under [`C1Policy::Execute`](crate::config::C1Policy::Execute)).
    #[default]
    St,
    /// BEL (0x07), accepted for OSC only (xterm extension).
    Bel,
}

/// A completed control sequence (ECMA-48 section 5.4).
#[derive(Clone, Copy, Debug)]
pub struct Csi<'a> {
    /// Parameters.
    pub params: &'a Params,
    /// Private-parameter marker: one of `<`, `=`, `>`, `?` when it is the
    /// first byte of the parameter string (ECMA-48 5.4.1 note; DEC private
    /// sequences). A marker anywhere else makes the sequence ignored.
    pub private: Option<u8>,
    /// Intermediate bytes (0x20..=0x2F), at most
    /// [`MAX_INTERMEDIATES`](crate::config::MAX_INTERMEDIATES).
    pub intermediates: &'a [u8],
    /// Final byte (0x40..=0x7E).
    pub final_byte: u8,
    /// More than [`MAX_PARAMS`] values were received; the excess was dropped.
    pub params_truncated: bool,
}

/// The header of a device control string, delivered when its final byte
/// arrives; the data follows through [`Perform::dcs_put`].
#[derive(Clone, Copy, Debug)]
pub struct Dcs<'a> {
    /// Parameters.
    pub params: &'a Params,
    /// Private-parameter marker, as for [`Csi::private`].
    pub private: Option<u8>,
    /// Intermediate bytes.
    pub intermediates: &'a [u8],
    /// Final byte.
    pub final_byte: u8,
    /// Parameters were truncated.
    pub params_truncated: bool,
}

/// A completed operating system command.
#[derive(Clone, Copy, Debug)]
pub struct Osc<'a> {
    /// The payload between `ESC ]` and the terminator, UTF-8 re-encoded by the
    /// decoder (invalid input appears as U+FFFD). At most
    /// [`Limits::osc_max_bytes`](crate::config::Limits::osc_max_bytes).
    pub payload: &'a [u8],
    /// Terminator used.
    pub terminator: Terminator,
}

impl<'a> Osc<'a> {
    /// The payload split on `;`. The first item is the command number.
    pub fn fields(&self) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.payload.split(|b| *b == b';')
    }

    /// The leading decimal command number (`Ps`), if well formed and below
    /// 100 000.
    pub fn command(&self) -> Option<u32> {
        let first = self.payload.split(|b| *b == b';').next()?;
        if first.is_empty() || first.len() > 5 || !first.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(first.iter().fold(0u32, |n, d| n * 10 + u32::from(d - b'0')))
    }
}

/// Kind of a string sequence other than OSC and DCS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StringKind {
    /// Start of String (`ESC X`).
    Sos,
    /// Privacy Message (`ESC ^`).
    Pm,
    /// Application Program Command (`ESC _`). Kitty graphics uses it (later
    /// phase).
    Apc,
}

/// Receives parser actions.
///
/// Implementations must not panic on any argument: everything here is derived
/// from attacker-controlled bytes.
pub trait Perform {
    /// A printable character (graphic character in ECMA-48 terms) in the
    /// ground state, already UTF-8 decoded. Never a control.
    fn print(&mut self, c: char);

    /// A run of printable ASCII bytes (0x20..=0x7E) in the ground state. The
    /// parser's fast path delivers ASCII this way; the default forwards to
    /// [`Perform::print`]. The executor overrides it for throughput.
    fn print_ascii(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.print(char::from(b));
        }
    }

    /// A run of printable non-ASCII characters (each U+00A0 or above) in the
    /// ground state, as the parser's UTF-8 fast path decodes them: the same
    /// characters, in order, that [`Perform::print`] would receive one by
    /// one. The default forwards to [`Perform::print`]; the executor
    /// overrides it for throughput.
    fn print_chars(&mut self, chars: &[char]) {
        for &c in chars {
            self.print(c);
        }
    }

    /// A C0 control (0x00..=0x1F, never ESC) or, under
    /// [`C1Policy::Execute`](crate::config::C1Policy::Execute), a C1 control
    /// (0x80..=0x9F) that is not a sequence introducer. Inside a CSI or escape
    /// sequence, C0 controls execute immediately and the sequence continues
    /// (DEC parser "execute" action).
    fn execute(&mut self, control: u8);

    /// A complete control sequence.
    fn csi_dispatch(&mut self, csi: &Csi<'_>);

    /// A complete escape sequence `ESC I* F` (ECMA-48 5.3, 13.2). In VT52 mode
    /// every `ESC F` except `ESC Y` arrives here with no intermediates.
    fn esc_dispatch(&mut self, intermediates: &[u8], final_byte: u8);

    /// A complete OSC. Over-long OSCs are discarded and never dispatched.
    fn osc_dispatch(&mut self, osc: &Osc<'_>) {
        let _ = osc;
    }

    /// Start of a DCS. Executor rule (spec "Daemon support"): data received
    /// between hook and unhook may only be buffered, never acted on, until
    /// [`Perform::dcs_unhook`].
    fn dcs_hook(&mut self, dcs: &Dcs<'_>) {
        let _ = dcs;
    }

    /// DCS data, in chunks of any size.
    fn dcs_put(&mut self, data: &[u8]) {
        let _ = data;
    }

    /// End of the DCS (terminated or aborted). `aborted` is true for CAN, SUB
    /// or an ESC that does not form ST; the executor then discards the buffer.
    fn dcs_unhook(&mut self, aborted: bool) {
        let _ = aborted;
    }

    /// A complete SOS, PM or APC string. Over-long strings are discarded.
    fn string_dispatch(&mut self, kind: StringKind, payload: &[u8]) {
        let _ = (kind, payload);
    }

    /// VT52 direct cursor address `ESC Y line column` (both 0-based, already
    /// decoded from `value - 0x20`). Only in VT52 mode.
    fn vt52_cursor_position(&mut self, line: u8, column: u8) {
        let _ = (line, column);
    }

    /// Polled by the parser after every ESC and CSI dispatch: a grammar the
    /// executor wants from the next byte on (DECANM reset enters VT52 mode;
    /// VT52 `ESC <` leaves it). Taking the request clears it.
    fn take_mode_request(&mut self) -> Option<super::ParserMode> {
        None
    }

    /// Only from [`Parser::advance_tracked`](super::Parser::advance_tracked),
    /// before each step: `after` is the offset just after the byte the step
    /// begins at, `ground` the last offset at which the parser was in its
    /// ground state (`usize::MAX`: before this call).
    fn track(&mut self, after: usize, ground: usize) {
        let _ = (after, ground);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_groups_and_defaults() {
        // 38:2::10:20:30 ; (empty) ; 5
        let p = Params::from_parts(&[
            (Some(38), false),
            (Some(2), true),
            (None, true),
            (Some(10), true),
            (Some(20), true),
            (Some(30), true),
            (None, false),
            (Some(5), false),
        ]);
        let g: Vec<_> = p.groups().collect();
        assert_eq!(g.len(), 3);
        assert_eq!(g[0], (0, &[38, 2, 0, 10, 20, 30][..]));
        assert_eq!(g[1].0, 6);
        assert_eq!(p.get(2), None);
        assert_eq!(p.nonzero_or(6, 1), 1);
        assert_eq!(p.nonzero_or(7, 1), 5);
        assert_eq!(p.get(99), None);
    }

    #[test]
    fn osc_command_number() {
        let o = Osc {
            payload: b"52;c;aGk=",
            terminator: Terminator::Bel,
        };
        assert_eq!(o.command(), Some(52));
        assert_eq!(o.fields().count(), 3);
        let bad = Osc {
            payload: b"9999999;x",
            terminator: Terminator::St,
        };
        assert_eq!(bad.command(), None);
    }
}
