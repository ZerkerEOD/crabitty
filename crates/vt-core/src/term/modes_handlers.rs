//! Mode setting and its side effects. Owned by WP-term-b.
//!
//! Sources: ECMA-48 8.3.125 SM / 8.3.106 RM and chapter 7 (modes); xterm
//! ctlseqs "Set Mode", "DEC Private Mode Set (DECSET)", "DEC Private Mode
//! Reset (DECRST)", "Save DEC Private Mode Values (XTSAVE)", "Restore DEC
//! Private Mode Values (XTRESTORE)"; the VT510 programmer reference for
//! DECCOLM, DECOM, DECLRMM, DECANM, DECSCL; DEC STD 070.

use super::state::{Margins, Protection};
use super::{Mode, TermState};
use crate::event::Event;
use crate::grid::{Grid, Screen, Size};
use crate::parser::{Csi, Params, ParserMode};

/// DEC private modes whose change the input encoders must see
/// (`Event::InputModesChanged`).
const INPUT_MODES: &[u16] = &[
    1, 9, 66, 67, 1000, 1002, 1003, 1004, 1005, 1006, 1007, 1015, 1016, 2004,
];

/// The alternate-screen modes; at most one of them reads as set, the one
/// that entered the alternate screen.
const ALT_MODES: [u16; 3] = [47, 1047, 1049];

/// Each top-level parameter of a mode list (sub-parameters are not part of
/// SM/RM and are skipped; an empty parameter selects nothing).
fn mode_numbers(params: &Params) -> impl Iterator<Item = u16> + '_ {
    params.groups().filter_map(|(i, _)| params.get(i))
}

impl TermState {
    /// DECKPAM (`ESC =`): sets mode 66 (application keypad).
    pub(super) fn deckpam(&mut self) {
        self.set_dec_mode(66, true);
    }

    /// DECKPNM (`ESC >`): resets mode 66.
    pub(super) fn deckpnm(&mut self) {
        self.set_dec_mode(66, false);
    }

    /// SM (`CSI Pm h`).
    pub(super) fn sm(&mut self, csi: &Csi<'_>) {
        for n in mode_numbers(csi.params) {
            self.set_ansi_mode(n, true);
        }
    }

    /// RM (`CSI Pm l`).
    pub(super) fn rm(&mut self, csi: &Csi<'_>) {
        for n in mode_numbers(csi.params) {
            self.set_ansi_mode(n, false);
        }
    }

    /// DECSET (`CSI ? Pm h`).
    pub(super) fn decset(&mut self, csi: &Csi<'_>) {
        for n in mode_numbers(csi.params) {
            self.set_dec_mode(n, true);
        }
    }

    /// DECRST (`CSI ? Pm l`).
    pub(super) fn decrst(&mut self, csi: &Csi<'_>) {
        for n in mode_numbers(csi.params) {
            self.set_dec_mode(n, false);
        }
    }

    /// XTSAVE (`CSI ? Pm s`): remembers the current value of each listed
    /// known DEC mode. One slot per mode; saving again replaces it, so the
    /// list never exceeds `KNOWN_MODES`.
    pub(super) fn xtsave(&mut self, csi: &Csi<'_>) {
        for n in mode_numbers(csi.params) {
            let mode = Mode::Dec(n);
            let Some(on) = self.modes.state(mode).as_bool() else {
                continue;
            };
            if !super::KNOWN_MODES.iter().any(|(m, _)| *m == mode) {
                continue;
            }
            match self.saved_modes.iter_mut().find(|(m, _)| *m == mode) {
                Some(slot) => slot.1 = on,
                None => self.saved_modes.push((mode, on)),
            }
        }
    }

    /// XTRESTORE (`CSI ? Pm r`): sets each listed mode back to its saved
    /// value, with the usual side effects. Modes never saved are left alone.
    pub(super) fn xtrestore(&mut self, csi: &Csi<'_>) {
        for n in mode_numbers(csi.params) {
            let saved = self
                .saved_modes
                .iter()
                .find(|(m, _)| *m == Mode::Dec(n))
                .map(|(_, on)| *on);
            if let Some(on) = saved {
                self.set_dec_mode(n, on);
            }
        }
    }

    /// DECSCL (`CSI Pl ; Pc " p`, VT510): Pl 61..=65 selects the conformance
    /// level and performs a soft reset (DEC STD 070: DECSCL implies DECSTR).
    /// Pc 1 (or level 61, VT100) selects 7-bit replies; 0 or 2 selects 8-bit
    /// replies, which S8C1T grants only under `C1Policy::Execute`. Any other
    /// level is ignored.
    pub(super) fn decscl(&mut self, csi: &Csi<'_>) {
        let level = csi.params.get(0).unwrap_or(0);
        if !(61..=65).contains(&level) {
            return;
        }
        let empty = Params::new();
        self.decstr(&Csi {
            params: &empty,
            private: None,
            intermediates: b"!",
            final_byte: b'p',
            params_truncated: false,
        });
        self.conformance_level = level;
        match (level, csi.params.get(1).unwrap_or(0)) {
            (61, _) | (_, 1) => self.s7c1t(),
            (_, 0 | 2) => self.s8c1t(),
            _ => {}
        }
    }

    /// One ANSI mode (ECMA-48 chapter 7): KAM 2 (stored), IRM 4, LNM 20.
    /// SRM 12 is permanently set; unknown modes are ignored.
    pub(super) fn set_ansi_mode(&mut self, n: u16, on: bool) {
        if self.modes.set(Mode::Ansi(n), on) && n == 20 {
            self.emit(Event::InputModesChanged);
        }
    }

    /// One DEC private mode with its side effects.
    pub(super) fn set_dec_mode(&mut self, n: u16, on: bool) {
        match n {
            2 => self.decanm(on),
            3 => self.deccolm(on),
            5 => {
                if self.modes.set(Mode::Dec(5), on) {
                    // Spec 5 "Damage": reverse video sets full damage.
                    self.grid_mut().mark_full_damage();
                }
            }
            6 => {
                // DEC STD 070 DECOM: set or reset, the cursor goes home.
                self.modes.set(Mode::Dec(6), on);
                self.home();
            }
            12 => {
                // xterm ctlseqs mode 12: start/stop blinking the cursor.
                self.modes.set(Mode::Dec(12), on);
                self.cursor_blink = on;
            }
            69 => {
                // VT510 DECLRMM: resetting returns the left and right
                // margins to the page edges.
                self.modes.set(Mode::Dec(69), on);
                if !on {
                    self.margins.left = 0;
                    self.margins.right = self.cols() - 1;
                }
            }
            47 | 1047 => {
                if on {
                    self.enter_alternate(n, false);
                } else {
                    self.leave_alternate(n == 1047);
                }
            }
            1048 => {
                // xterm ctlseqs: save / restore cursor as in DECSC / DECRC.
                if on {
                    self.decsc();
                } else {
                    self.decrc();
                }
            }
            1049 => {
                // xterm ctlseqs: save cursor as DECSC, switch, clear;
                // reset: "Use Normal Screen Buffer and restore cursor as in
                // DECRC", also when the normal screen is already active
                // (the primary screen's DECSC slot is used).
                if on {
                    self.decsc();
                    self.enter_alternate(1049, true);
                } else {
                    self.leave_alternate(false);
                    self.decrc();
                }
            }
            // DECNCSM is a VT510 (level 5) feature (VT510 DECSCL, DECNCSM).
            95 if self.conformance_level < 65 => {}
            2026 => {
                let was = self.modes.get(Mode::Dec(2026));
                if self.modes.set(Mode::Dec(2026), on) && was != on {
                    self.emit(Event::SynchronizedOutput(on));
                }
            }
            _ => {
                if self.modes.set(Mode::Dec(n), on) {
                    self.mouse_mode_changed(n, on);
                    if INPUT_MODES.contains(&n) {
                        self.emit(Event::InputModesChanged);
                    }
                }
            }
        }
    }

    /// The home position: the top-left of the margins under DECOM, else the
    /// top-left of the screen.
    pub(super) fn home(&mut self) {
        let (row, col) = if self.origin() {
            let r = self.region();
            (r.top, r.left)
        } else {
            (0, 0)
        };
        self.set_pos(row, col);
    }

    /// Margins covering the whole screen.
    pub(super) fn full_margins(&self) -> Margins {
        Margins {
            top: 0,
            bottom: self.rows() - 1,
            left: 0,
            right: self.cols() - 1,
        }
    }

    /// DECANM (VT100 User Guide, "ANSI/VT52 mode"): reset selects VT52
    /// mode, in which the parser understands only VT52 escapes until
    /// `ESC <`. Setting it while already in ANSI mode does nothing.
    fn decanm(&mut self, on: bool) {
        if !on && self.modes.get(Mode::Dec(2)) {
            self.modes.set(Mode::Dec(2), false);
            self.mode_request = Some(ParserMode::Vt52);
        }
    }

    /// DECCOLM (VT510; xterm ctlseqs "Allow 80 ⇒ 132 mode", mode 40): only
    /// while mode 40 is set. The screen becomes 132 (set) or 80 (reset)
    /// columns wide, is cleared unless DECNCSM (95) is set, the margins are
    /// reset and the cursor goes home. The embedder learns of the new size
    /// through `Event::SizeChanged`.
    fn deccolm(&mut self, on: bool) {
        if !self.modes.get(Mode::Dec(40)) {
            return;
        }
        self.modes.set(Mode::Dec(3), on);
        let size = Size::new(if on { 132 } else { 80 }, self.rows());
        let size = crate::config::clamp_size(size);
        if size != self.config.size {
            self.resize(size);
        }
        self.margins = self.full_margins();
        if !self.modes.get(Mode::Dec(95)) {
            let st = self.erase_style_id();
            let rows = self.rows();
            self.grid_mut().erase_rows(0..rows, st, false);
            self.images_clear_visible();
        }
        self.set_pos(0, 0);
        self.emit(Event::SizeChanged {
            cols: size.cols,
            rows: size.rows,
        });
    }

    /// Switches to the alternate screen (allocating it on first use) and
    /// records `mode` as the one in force. With `clear`, the alternate
    /// screen is cleared after the switch (1049).
    fn enter_alternate(&mut self, mode: u16, clear: bool) {
        if self.active != Screen::Alternate {
            if self.alternate.is_none() {
                self.alternate = Some(Grid::new(Screen::Alternate, self.config.size));
            }
            self.switch_screen(Screen::Alternate);
        }
        for m in ALT_MODES {
            self.modes.set(Mode::Dec(m), m == mode);
        }
        if clear {
            let st = self.erase_style_id();
            let rows = self.rows();
            self.grid_mut().erase_rows(0..rows, st, false);
            self.images_clear_alternate();
        }
    }

    /// Returns to the primary screen; with `clear` (1047) the alternate
    /// screen is cleared first. Returns whether a switch happened.
    fn leave_alternate(&mut self, clear: bool) -> bool {
        for m in ALT_MODES {
            self.modes.set(Mode::Dec(m), false);
        }
        if self.active != Screen::Alternate {
            return false;
        }
        if clear {
            let st = self.erase_style_id();
            let rows = self.rows();
            self.grid_mut().erase_rows(0..rows, st, false);
            self.images_clear_alternate();
        }
        self.switch_screen(Screen::Primary);
        true
    }

    /// Makes `screen` active: the cursor keeps its position, the pen's
    /// cached style id is dropped (ids belong to one grid), the grapheme
    /// join position is cleared (spec "Grapheme clusters"), damage is full.
    fn switch_screen(&mut self, screen: Screen) {
        self.active = screen;
        self.capture.screen(screen == Screen::Alternate);
        self.cursor.pen.style_id = None;
        self.last_print = None;
        self.grid_mut().mark_full_damage();
        self.emit(Event::ScreenChanged);
        self.emit(Event::InputModesChanged);
    }

    /// Resets the WP-term-b state that RIS clears and that `full_reset`
    /// (WP-term-a) does not know about.
    pub(super) fn reset_modes_state(&mut self) {
        self.protection = Protection::Off;
        self.attr_change_rect = false;
        self.conformance_level = 65;
    }

    /// RIS, before the reset: a screen that DECCOLM made 132 columns wide
    /// returns to 80 (VT510 RIS: the power-up column mode; DECCOLM reset is
    /// 80 columns). The embedder learns of it through `Event::SizeChanged`.
    /// Only the in-band RIS does this; `Terminal::reset` keeps the size.
    pub(super) fn ris_column_mode(&mut self) {
        if self.modes.get(Mode::Dec(3)) && self.cols() != 80 {
            let size = crate::config::clamp_size(Size::new(80, self.rows()));
            self.resize(size);
            self.emit(Event::SizeChanged {
                cols: size.cols,
                rows: size.rows,
            });
        }
    }

    /// DECSTR, the WP-term-b part:
    /// - DECLRMM is reset (the left/right margins are already full, VT510
    ///   DECSTR "margins: full screen"); xterm's DECSTR resets it as well
    ///   (esctest2 `DECSET_DECLRMM_ModeResetByDECSTR`);
    /// - DECNRCM is reset (VT510 DECSTR table: "National replacement
    ///   character set: Multinational set");
    /// - reverse wraparound (xterm modes 45 and 1045) is reset with DECAWM,
    ///   whose adjunct it is (ctlseqs: it acts only while DECAWM is set);
    ///   esctest2 `test_DECSTR_ReverseWraparound` asserts it is off after
    ///   DECSTR;
    /// - the protection model returns to its power-on state (none): VT510
    ///   DECSTR table, "Select character attribute (DECSCA): Normal". Cells
    ///   guarded by SPA earlier no longer stop ED, EL and ECH.
    pub(super) fn soft_reset_modes(&mut self) {
        for m in [69, 42, 45, 1045] {
            self.modes.set(Mode::Dec(m), false);
        }
        self.protection = Protection::Off;
    }
}

#[cfg(test)]
mod tests {
    use super::super::TermState;
    use super::Mode;
    use crate::config::Config;
    use crate::grid::Size;
    use crate::parser::Parser;

    fn st(cols: u16, rows: u16) -> (Parser, TermState) {
        let config = Config {
            size: Size::new(cols, rows),
            ..Config::default()
        }
        .sanitized();
        (
            Parser::new(&config.limits, config.c1),
            TermState::new(config),
        )
    }

    #[test]
    fn xtsave_slots_are_bounded() {
        let (mut p, mut t) = st(5, 2);
        for _ in 0..100 {
            p.advance(&mut t, b"\x1b[?1;7;2004;9999;2027s");
        }
        assert_eq!(t.saved_modes.len(), 3);
    }

    #[test]
    fn alt_mode_bits_follow_the_screen() {
        // Only the mode that entered the alternate screen reads as set.
        let (mut p, mut t) = st(5, 2);
        p.advance(&mut t, b"\x1b[?47h\x1b[?1049h");
        assert!(!t.modes.get(Mode::Dec(47)));
        assert!(t.modes.get(Mode::Dec(1049)));
        p.advance(&mut t, b"\x1b[?47l");
        assert!(!t.modes.get(Mode::Dec(1049)));
        assert_eq!(t.active, crate::grid::Screen::Primary);
    }

    #[test]
    fn decscl_selects_reply_controls() {
        let config = Config {
            c1: crate::config::C1Policy::Execute,
            ..Config::default()
        }
        .sanitized();
        let mut p = Parser::new(&config.limits, config.c1);
        let mut t = TermState::new(config);
        p.advance(&mut t, b"\x1b[65;2\"p");
        assert!(t.reply_c1);
        assert_eq!(t.conformance_level, 65);
        p.advance(&mut t, b"\x1b[62;1\"p");
        assert!(!t.reply_c1);
        p.advance(&mut t, b"\x1b[64;0\"p");
        assert!(t.reply_c1);
        p.advance(&mut t, b"\x1b[61;0\"p");
        assert!(!t.reply_c1);
        assert_eq!(t.conformance_level, 61);
    }
}
