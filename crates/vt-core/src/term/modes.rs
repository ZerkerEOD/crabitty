//! Terminal modes: identification, DECRQM states, and storage. Owned by
//! WP-term-b (set/reset handlers live in `modes_handlers.rs`).

/// A terminal mode, identified the way the set/reset sequences name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Mode {
    /// An ANSI mode, set and reset with `CSI Pm h` / `CSI Pm l` (ECMA-48 SM/RM).
    Ansi(u16),
    /// A DEC private mode, set and reset with `CSI ? Pm h` / `CSI ? Pm l`.
    Dec(u16),
}

/// The answer to DECRQM (`CSI ? Ps $ p`, DEC STD 070; reply `Pm` values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModeState {
    /// 0: not recognised.
    NotRecognized,
    /// 1: set.
    Set,
    /// 2: reset.
    Reset,
    /// 3: permanently set.
    PermanentlySet,
    /// 4: permanently reset.
    PermanentlyReset,
}

impl ModeState {
    /// `Some(true)` for set, `Some(false)` for reset, `None` if not recognised.
    pub fn as_bool(self) -> Option<bool> {
        match self {
            Self::Set | Self::PermanentlySet => Some(true),
            Self::Reset | Self::PermanentlyReset => Some(false),
            Self::NotRecognized => None,
        }
    }

    /// The DECRQM `Pm` value.
    pub fn decrqm_value(self) -> u8 {
        match self {
            Self::NotRecognized => 0,
            Self::Set => 1,
            Self::Reset => 2,
            Self::PermanentlySet => 3,
            Self::PermanentlyReset => 4,
        }
    }
}

/// Every mode Phase 1 recognises, with its power-on value. Modes not listed
/// answer DECRQM with 0 and are ignored by SM/RM. Permanent modes are listed
/// in [`PERMANENT_MODES`].
pub const KNOWN_MODES: &[(Mode, bool)] = &[
    (Mode::Ansi(2), false),   // KAM: accepted, keyboard never locked
    (Mode::Ansi(4), false),   // IRM
    (Mode::Ansi(20), false),  // LNM
    (Mode::Dec(1), false),    // DECCKM
    (Mode::Dec(2), true),     // DECANM (reset = VT52 mode)
    (Mode::Dec(3), false),    // DECCOLM (effective only with mode 40)
    (Mode::Dec(4), false),    // DECSCLM: stored, no effect
    (Mode::Dec(5), false),    // DECSCNM reverse video
    (Mode::Dec(6), false),    // DECOM
    (Mode::Dec(7), true),     // DECAWM
    (Mode::Dec(8), true),     // DECARM: stored, no effect
    (Mode::Dec(9), false),    // X10 mouse
    (Mode::Dec(12), false),   // cursor blink (att610)
    (Mode::Dec(18), false),   // DECPFF: stored, no effect (no printer)
    (Mode::Dec(19), false),   // DECPEX: stored, no effect (no printer)
    (Mode::Dec(25), true),    // DECTCEM
    (Mode::Dec(35), false),   // DECHEBM: stored, no effect (keyboard mapping)
    (Mode::Dec(40), false),   // allow 80/132 switching
    (Mode::Dec(41), false),   // xterm more(1) fix (HT after the last column)
    (Mode::Dec(42), false),   // DECNRCM: stored, no effect (no NRC sets)
    (Mode::Dec(45), false),   // reverse wraparound
    (Mode::Dec(47), false),   // alternate screen
    (Mode::Dec(66), false),   // DECNKM
    (Mode::Dec(67), false),   // DECBKM
    (Mode::Dec(69), false),   // DECLRMM
    (Mode::Dec(95), false),   // DECNCSM
    (Mode::Dec(1000), false), // mouse normal
    (Mode::Dec(1002), false), // mouse button-event
    (Mode::Dec(1003), false), // mouse any-event
    (Mode::Dec(1004), false), // focus events
    (Mode::Dec(1005), false), // mouse UTF-8
    (Mode::Dec(1006), false), // mouse SGR
    (Mode::Dec(1007), false), // alternate scroll
    (Mode::Dec(1015), false), // mouse urxvt
    (Mode::Dec(1016), false), // mouse SGR pixels
    (Mode::Dec(1045), false), // extended reverse wraparound
    (Mode::Dec(1047), false), // alternate screen, clear on leave
    (Mode::Dec(1048), false), // save cursor
    (Mode::Dec(1049), false), // 1047 + 1048
    (Mode::Dec(2004), false), // bracketed paste
    (Mode::Dec(2026), false), // synchronized output
];

/// Modes that cannot be changed. Mode 2027 reports grapheme clustering as
/// permanently enabled (the "terminal-unicode-core" proposal's DECRQM
/// convention): this engine always clusters. Mode 12 of ANSI (SRM) is
/// permanently set: no local echo.
///
/// The VT510 programmer reference marks these modes "permanently reset"
/// (DECRQM, Table 5–7: GATM 1, SRTM 5, VEM 7, HEM 10, PUM 11, FEAM 13,
/// FETM 14, MATM 15, TTM 16, SATM 17, TSM 18, EBM 19; Table 5–8: DECHCCM
/// 60), and this engine implements none of them either; DECRQM answers 4
/// (DECRPM "Permanently reset").
pub const PERMANENT_MODES: &[(Mode, ModeState)] = &[
    (Mode::Ansi(1), ModeState::PermanentlyReset),
    (Mode::Ansi(5), ModeState::PermanentlyReset),
    (Mode::Ansi(7), ModeState::PermanentlyReset),
    (Mode::Ansi(10), ModeState::PermanentlyReset),
    (Mode::Ansi(11), ModeState::PermanentlyReset),
    (Mode::Ansi(12), ModeState::PermanentlySet),
    (Mode::Ansi(13), ModeState::PermanentlyReset),
    (Mode::Ansi(14), ModeState::PermanentlyReset),
    (Mode::Ansi(15), ModeState::PermanentlyReset),
    (Mode::Ansi(16), ModeState::PermanentlyReset),
    (Mode::Ansi(17), ModeState::PermanentlyReset),
    (Mode::Ansi(18), ModeState::PermanentlyReset),
    (Mode::Ansi(19), ModeState::PermanentlyReset),
    (Mode::Dec(60), ModeState::PermanentlyReset),
    (Mode::Dec(2027), ModeState::PermanentlySet),
];

/// Current mode values. Bit `i` is [`KNOWN_MODES`]`[i]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Modes {
    bits: u64,
}

const _: () = assert!(KNOWN_MODES.len() <= 64);

impl Default for Modes {
    fn default() -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < KNOWN_MODES.len() {
            if KNOWN_MODES[i].1 {
                bits |= 1 << i;
            }
            i += 1;
        }
        Self { bits }
    }
}

/// Bit of `mode` in [`Modes`]; a compile error (const panic) if `mode` is
/// not in [`KNOWN_MODES`].
const fn known_bit(mode: Mode) -> u64 {
    let mut i = 0;
    while i < KNOWN_MODES.len() {
        let same = match (KNOWN_MODES[i].0, mode) {
            (Mode::Ansi(a), Mode::Ansi(b)) | (Mode::Dec(a), Mode::Dec(b)) => a == b,
            _ => false,
        };
        if same {
            return 1 << i;
        }
        i += 1;
    }
    panic!("mode not in KNOWN_MODES")
}

const DECAWM_BIT: u64 = known_bit(Mode::Dec(7));
const DECLRMM_BIT: u64 = known_bit(Mode::Dec(69));
const DECOM_BIT: u64 = known_bit(Mode::Dec(6));
const IRM_BIT: u64 = known_bit(Mode::Ansi(4));
const LNM_BIT: u64 = known_bit(Mode::Ansi(20));

impl Modes {
    fn index(mode: Mode) -> Option<usize> {
        KNOWN_MODES.iter().position(|(m, _)| *m == mode)
    }

    /// DECAWM (mode 7), without the lookup by `Mode`.
    #[inline]
    pub(crate) fn awm(self) -> bool {
        self.bits & DECAWM_BIT != 0
    }

    /// DECLRMM (mode 69).
    #[inline]
    pub(crate) fn lrmm(self) -> bool {
        self.bits & DECLRMM_BIT != 0
    }

    /// DECOM (mode 6).
    #[inline]
    pub(crate) fn origin(self) -> bool {
        self.bits & DECOM_BIT != 0
    }

    /// IRM (ANSI mode 4).
    #[inline]
    pub(crate) fn irm(self) -> bool {
        self.bits & IRM_BIT != 0
    }

    /// LNM (ANSI mode 20).
    #[inline]
    pub(crate) fn lnm(self) -> bool {
        self.bits & LNM_BIT != 0
    }

    /// DECRQM state of `mode`.
    pub(crate) fn state(&self, mode: Mode) -> ModeState {
        if let Some((_, s)) = PERMANENT_MODES.iter().find(|(m, _)| *m == mode) {
            return *s;
        }
        match Self::index(mode) {
            Some(i) if self.bits & (1 << i) != 0 => ModeState::Set,
            Some(_) => ModeState::Reset,
            None => ModeState::NotRecognized,
        }
    }

    /// Whether `mode` is set (false if unknown).
    pub(crate) fn get(&self, mode: Mode) -> bool {
        self.state(mode).as_bool().unwrap_or(false)
    }

    /// Stores a value. Unknown and permanent modes are ignored; returns
    /// whether the mode is known and changeable. Side effects (screen switch,
    /// DECCOLM, …) are the handler's job.
    pub(crate) fn set(&mut self, mode: Mode, on: bool) -> bool {
        match Self::index(mode) {
            Some(i) => {
                if on {
                    self.bits |= 1 << i;
                } else {
                    self.bits &= !(1 << i);
                }
                true
            }
            None => false,
        }
    }

    /// Modes whose value differs from power-on, for snapshots.
    pub(crate) fn non_default(&self) -> impl Iterator<Item = (Mode, bool)> + '_ {
        let d = Self::default();
        KNOWN_MODES
            .iter()
            .enumerate()
            .filter(move |(i, _)| (self.bits ^ d.bits) & (1 << i) != 0)
            .map(move |(i, (m, _))| (*m, self.bits & (1 << i) != 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_states() {
        let mut m = Modes::default();
        assert_eq!(m.state(Mode::Dec(7)), ModeState::Set);
        assert_eq!(m.state(Mode::Dec(6)), ModeState::Reset);
        assert_eq!(m.state(Mode::Dec(9999)), ModeState::NotRecognized);
        assert_eq!(m.state(Mode::Dec(2027)), ModeState::PermanentlySet);
        assert!(!m.set(Mode::Dec(2027), false));
        assert!(m.set(Mode::Dec(2004), true));
        assert!(m.get(Mode::Dec(2004)));
        assert_eq!(
            m.non_default().collect::<Vec<_>>(),
            [(Mode::Dec(2004), true)]
        );
        assert_eq!(ModeState::PermanentlyReset.decrqm_value(), 4);
    }

    #[test]
    fn hot_mode_bits_match_lookup() {
        let mut m = Modes::default();
        for on in [true, false] {
            for (mode, f) in [
                (Mode::Dec(7), Modes::awm as fn(Modes) -> bool),
                (Mode::Dec(69), Modes::lrmm),
                (Mode::Dec(6), Modes::origin),
                (Mode::Ansi(4), Modes::irm),
                (Mode::Ansi(20), Modes::lnm),
            ] {
                m.set(mode, on);
                assert_eq!(f(m), m.get(mode), "{mode:?}");
            }
        }
    }

    #[test]
    fn decrqm_states_follow_vt510_tables() {
        // VT510 DECRQM Tables 5-7 and 5-8: "*" modes are permanently reset;
        // DECPFF, DECPEX, DECHEBM and DECNRCM are ordinary set/reset modes
        // (power-on reset per their VT510 pages).
        let mut m = Modes::default();
        for a in [1, 5, 7, 10, 11, 13, 14, 15, 16, 17, 18, 19] {
            assert_eq!(m.state(Mode::Ansi(a)), ModeState::PermanentlyReset, "{a}");
            assert!(!m.set(Mode::Ansi(a), true), "{a}");
        }
        assert_eq!(m.state(Mode::Dec(60)), ModeState::PermanentlyReset);
        assert_eq!(m.state(Mode::Ansi(12)), ModeState::PermanentlySet);
        for d in [18, 19, 35, 41, 42] {
            assert_eq!(m.state(Mode::Dec(d)), ModeState::Reset, "{d}");
            assert!(m.set(Mode::Dec(d), true));
            assert_eq!(m.state(Mode::Dec(d)), ModeState::Set, "{d}");
        }
        // Permanent modes never sit in KNOWN_MODES.
        for (p, _) in PERMANENT_MODES {
            assert!(!KNOWN_MODES.iter().any(|(k, _)| k == p), "{p:?}");
        }
    }
}
