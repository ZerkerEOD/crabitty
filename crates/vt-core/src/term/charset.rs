//! Character sets (ECMA-35 designation and invocation as used by DEC).
//! Owned by WP-term-b.
//!
//! Sources: ECMA-35 (ISO 2022) sections 13 and 14; VT510 programmer
//! reference, "Character Sets" (SCS, LS0..LS3R, SS2, SS3); xterm ctlseqs
//! "Controls beginning with ESC". The mapping tables are applied by
//! `print.rs`; this file only keeps the designation and invocation state.

use super::TermState;
use super::state::Charset;

impl TermState {
    /// SCS: designates a set into a G-set from `ESC I [I] F`.
    ///
    /// The first intermediate selects the G-set and the set size: `(` `)`
    /// `*` `+` designate a 94-character set into G0..G3; `-` `.` `/` a
    /// 96-character set into G1..G3. Recognised finals: `B` ASCII, `0` DEC
    /// Special Graphics, `A` United Kingdom (94) or ISO Latin-1 supplemental
    /// (96, which is DEC Supplemental's layout), `<` DEC Supplemental
    /// (user-preferred), `%5` DEC Supplemental Graphics, `>` DEC Technical.
    /// Anything else (national sets are not planned, spec 11) leaves the
    /// designation unchanged.
    pub(super) fn designate(&mut self, intermediates: &[u8], final_byte: u8) {
        let Some((&first, rest)) = intermediates.split_first() else {
            return;
        };
        let (g, ninety_six) = match first {
            b'(' => (0, false),
            b')' => (1, false),
            b'*' => (2, false),
            b'+' => (3, false),
            b'-' => (1, true),
            b'.' => (2, true),
            b'/' => (3, true),
            _ => return,
        };
        let set = match (ninety_six, rest, final_byte) {
            (false, [], b'B') => Charset::Ascii,
            (false, [], b'0') => Charset::DecSpecialGraphics,
            (false, [], b'A') => Charset::Uk,
            (false, [], b'<') => Charset::DecSupplemental,
            (false, [b'%'], b'5') => Charset::DecSupplemental,
            (false, [], b'>') => Charset::DecTechnical,
            (true, [], b'A') => Charset::DecSupplemental,
            _ => return,
        };
        if let Some(slot) = self.charsets.g.get_mut(g) {
            *slot = set;
        }
    }

    /// SS2 / SS3 (ECMA-35 9.4.2; `ESC N`, `ESC O`): the next printed
    /// graphic character comes from G2 / G3.
    pub(super) fn single_shift(&mut self, g: u8) {
        if matches!(g, 2 | 3) {
            self.charsets.single_shift = Some(g);
        }
    }

    /// LS0..LS3 (`gr` false: SI, SO, `ESC n`, `ESC o`) invoke G0..G3 into
    /// GL; LS1R..LS3R (`gr` true: `ESC ~`, `ESC }`, `ESC |`) invoke G1..G3
    /// into GR (ECMA-35 9.3).
    pub(super) fn locking_shift(&mut self, g: u8, gr: bool) {
        if g > 3 {
            return;
        }
        if gr {
            self.charsets.gr = g;
        } else {
            self.charsets.gl = g;
        }
    }
}
