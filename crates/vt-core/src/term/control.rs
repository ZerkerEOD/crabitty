//! C0 and C1 controls and the plain ESC functions. Owned by WP-term-a.

use super::state::{Charsets, CursorShape, Margins, TabStops};
use super::{Mode, TermState};
use crate::event::Event;
use crate::grid::{Screen, Style};
use crate::input::{MouseEncoding, MouseTracking};
use crate::parser::{Csi, ParserMode};

impl TermState {
    /// A C0 control (BEL, BS, HT, LF, VT, FF, CR, SO, SI, …) or, under
    /// `C1Policy::Execute`, a C1 control (IND, NEL, HTS, RI, SS2, SS3, …).
    /// Unknown controls are ignored.
    pub(super) fn execute_control(&mut self, control: u8) {
        match control {
            // BEL (ECMA-48 8.3.6).
            0x07 => self.emit(Event::Bell),
            // BS (8.3.5): one column left; clears the last-column flag.
            0x08 => self.move_left(1),
            // HT (8.3.60). With xterm's more(1) fix (DEC mode 41, the
            // `curses` resource: "work around a bug in the more(1) program
            // that causes it to incorrectly display lines that are exactly
            // the width of the window and are followed by a line beginning
            // with a tab", xterm(1) `-cu`), a tab while the last-column flag
            // is set first performs the pending wrap.
            0x09 => {
                if self.cursor.pending_wrap && self.awm() && self.dec(41) {
                    self.do_wrap();
                }
                self.tab_forward(1);
            }
            // LF, VT, FF (8.3.74, 8.3.161, 8.3.51): all index; LNM adds CR.
            0x0A..=0x0C => {
                self.index();
                if self.modes.lnm() {
                    self.carriage_return();
                }
            }
            // CR (8.3.15).
            0x0D => self.carriage_return(),
            // SO = LS1, SI = LS0 (ECMA-48 8.3.126, 8.3.128).
            0x0E => self.locking_shift(1, false),
            0x0F => self.locking_shift(0, false),
            // C1 under C1Policy::Execute (ECMA-48 5.3).
            0x84 => self.ind(),
            0x85 => self.nel(),
            0x88 => self.hts(),
            0x8D => self.ri(),
            0x8E => self.single_shift(2),
            0x8F => self.single_shift(3),
            0x96 => self.spa(),
            0x97 => self.epa(),
            0x9A => self.decid(),
            _ => {}
        }
    }

    /// IND (`ESC D`): index.
    pub(super) fn ind(&mut self) {
        self.index();
    }

    /// NEL (`ESC E`): next line.
    pub(super) fn nel(&mut self) {
        self.index();
        self.carriage_return();
    }

    /// HTS (`ESC H`): set a tab stop at the cursor column.
    pub(super) fn hts(&mut self) {
        let col = self.cursor.col;
        self.tabs.set(col, true);
    }

    /// RI (`ESC M`): reverse index.
    pub(super) fn ri(&mut self) {
        self.reverse_index();
    }

    /// Everything RIS resets (VT510 RIS; xterm). Keeps the size,
    /// configuration, titles, working directory, queued replies and
    /// events, outstanding clipboard requests and the statistics. Both grids
    /// keep their row-id sequence (`Grid::reset`); the alternate grid is
    /// released.
    pub(super) fn full_reset(&mut self) {
        let size = self.config.size;
        self.reset_primary_and_pins();
        self.alternate = None;
        if self.active != Screen::Primary {
            self.capture.screen(false);
        }
        self.active = Screen::Primary;
        self.cursor = super::state::Cursor::default();
        self.saved = [None, None];
        self.charsets = Charsets::default();
        self.modes = super::modes::Modes::default();
        self.saved_modes.clear();
        self.margins = Margins {
            top: 0,
            bottom: size.rows - 1,
            left: 0,
            right: size.cols - 1,
        };
        self.tabs = TabStops::every_eight(size.cols);
        self.cursor_shape = CursorShape::Block;
        self.cursor_blink = false;
        self.cursor_shape_chosen = false;
        self.title_stack.clear();
        self.colors = super::state::ColorOverrides::default();
        self.kitty = [Vec::new(), Vec::new()];
        self.modify_other_keys = 0;
        self.mouse_tracking = MouseTracking::Off;
        self.mouse_encoding = MouseEncoding::Default;
        self.last_print = None;
        self.last_char = None;
        self.dcs = None;
        self.reply_c1 = false;
        // "When resetting the terminal, all images that are visible on the
        // screen must be cleared"; the stored data goes too (inline-images
        // spec 7.2).
        self.graphics.reset();
        self.reset_modes_state();
    }

    /// RIS (`ESC c`): full reset. Emits `Event::Reset`.
    pub(super) fn ris(&mut self) {
        self.ris_column_mode();
        self.full_reset();
        self.emit(Event::Reset);
        self.emit(Event::InputModesChanged);
    }

    /// VT52 mode escape (VT100 user guide, "VT52 compatible mode"):
    /// `A B C D F G H I J K Z = > <`. `ESC <` requests ANSI mode from the
    /// parser through `mode_request`.
    pub(super) fn esc_vt52(&mut self, final_byte: u8) {
        match final_byte {
            b'A' => self.move_up(1),
            b'B' => self.move_down(1),
            b'C' => self.move_right(1),
            b'D' => self.move_left(1),
            // Graphics character set: not planned (spec 11); accepted.
            b'F' | b'G' => {}
            b'H' => self.set_pos(0, 0),
            b'I' => self.reverse_index(),
            b'J' => {
                let (row, col) = (self.cursor.row, self.cursor.col);
                let (rows, cols) = (self.rows(), self.cols());
                let st = self.erase_style_id();
                let g = self.grid_mut();
                g.erase(row, col..cols, st, false);
                g.erase_rows(row + 1..rows, st, false);
            }
            b'K' => {
                let (row, col) = (self.cursor.row, self.cursor.col);
                let cols = self.cols();
                let st = self.erase_style_id();
                self.grid_mut().erase(row, col..cols, st, false);
            }
            // Identify: "I am a VT100 in VT52 mode".
            b'Z' => self.reply(b"\x1b/Z"),
            b'=' => {
                self.modes.set(Mode::Dec(66), true);
                self.emit(Event::InputModesChanged);
            }
            b'>' => {
                self.modes.set(Mode::Dec(66), false);
                self.emit(Event::InputModesChanged);
            }
            b'<' => {
                self.modes.set(Mode::Dec(2), true);
                self.mode_request = Some(ParserMode::Ansi);
            }
            _ => {}
        }
    }

    /// DECSTR (`CSI ! p`): soft terminal reset (VT510 DECSTR table): cursor
    /// enabled, replace mode, absolute origin, no autowrap, keyboard
    /// unlocked, numeric keypad, normal cursor keys, full margins, default
    /// character sets, normal rendition, erasable characters, and the saved
    /// cursor state reset to home. The cursor does not move.
    pub(super) fn decstr(&mut self, csi: &Csi<'_>) {
        if !csi.params.is_empty() && csi.params.get(0).unwrap_or(0) != 0 {
            return;
        }
        for (mode, on) in [
            (Mode::Dec(25), true),
            (Mode::Ansi(4), false),
            (Mode::Dec(6), false),
            (Mode::Dec(7), false),
            (Mode::Ansi(2), false),
            (Mode::Dec(66), false),
            (Mode::Dec(1), false),
        ] {
            self.modes.set(mode, on);
        }
        let (rows, cols) = (self.rows(), self.cols());
        self.margins = Margins {
            top: 0,
            bottom: rows - 1,
            left: 0,
            right: cols - 1,
        };
        self.charsets = Charsets::default();
        self.cursor.pen.style = Style::DEFAULT;
        self.cursor.pen.style_id = None;
        self.cursor.pen.protected = false;
        self.cursor.pending_wrap = false;
        let i = self.screen_index();
        self.saved[i] = None;
        self.soft_reset_modes();
        self.emit(Event::InputModesChanged);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Mode, TermState};
    use crate::config::Config;
    use crate::grid::Size;
    use crate::parser::{Parser, ParserMode};

    #[test]
    fn vt52_mode_functions() {
        // VT100 User Guide, VT52 compatible mode. DECANM reset belongs to
        // WP-term-b; the parser and the mode are set directly here.
        let config = Config {
            size: Size::new(10, 4),
            ..Config::default()
        };
        let mut p = Parser::new(&config.limits, config.c1);
        let mut t = TermState::new(config);
        p.advance(&mut t, b"abcdef\r\nghij");
        t.modes.set(Mode::Dec(2), false);
        p.set_mode(ParserMode::Vt52);
        p.advance(&mut t, b"\x1bH\x1bB\x1bC\x1bK");
        assert_eq!((t.cursor.row, t.cursor.col), (1, 1));
        assert_eq!(t.primary.active_row(1).unwrap().text().trim_end(), "g");
        p.advance(&mut t, b"\x1bY\x22\x25X\x1bA\x1bD\x1bJ");
        assert_eq!((t.cursor.row, t.cursor.col), (1, 5));
        assert_eq!(t.primary.active_row(2).unwrap().text().trim_end(), "");
        p.advance(&mut t, b"\x1bZ\x1b=");
        assert_eq!(t.replies, b"\x1b/Z");
        assert!(t.modes.get(Mode::Dec(66)));
        p.advance(&mut t, b"\x1b<");
        assert!(t.modes.get(Mode::Dec(2)));
        assert_eq!(p.mode(), ParserMode::Ansi);
    }

    #[test]
    fn vt52_direct_cursor_address_out_of_range_keeps_that_coordinate() {
        // vttest menu 7 ("Test of VT52 mode") draws its rectangle with
        // ESC Y lines and columns beyond the screen and asserts "a centered
        // rectangle ... Only this, and nothing more": the top border needs an
        // out-of-range line to leave the line unchanged while the column
        // moves, and the "Foobar" clean-up needs an out-of-range column to
        // leave the column unchanged before ESC K. The DEC manuals (VT52,
        // VT100 user guide, VT102 user guide) give no other rule.
        let config = Config {
            size: Size::new(10, 4),
            ..Config::default()
        };
        let mut p = Parser::new(&config.limits, config.c1);
        let mut t = TermState::new(config);
        t.modes.set(Mode::Dec(2), false);
        p.set_mode(ParserMode::Vt52);
        // Line 2, column 3.
        p.advance(&mut t, b"\x1bY\x22\x23");
        assert_eq!((t.cursor.row, t.cursor.col), (2, 3));
        // Line 26 (out of range), column 5: only the column moves.
        p.advance(&mut t, b"\x1bY\x3a\x25");
        assert_eq!((t.cursor.row, t.cursor.col), (2, 5));
        // Line 1, column 82 (out of range): only the line moves.
        p.advance(&mut t, b"\x1bY\x21\x72");
        assert_eq!((t.cursor.row, t.cursor.col), (1, 5));
        // Both out of range: no move. The last line and column are in range.
        p.advance(&mut t, b"\x1bY\x7e\x7e");
        assert_eq!((t.cursor.row, t.cursor.col), (1, 5));
        p.advance(&mut t, b"\x1bY\x23\x29");
        assert_eq!((t.cursor.row, t.cursor.col), (3, 9));
    }
}
