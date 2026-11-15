//! Keyboard protocol state changes, and the terminal side of mouse
//! reporting. Owned by WP-input.
//!
//! Kitty keyboard protocol (sw.kovidgoyal.net/kitty/keyboard-protocol,
//! "Progressive enhancement"): one flag stack per screen; push onto a full
//! stack evicts the oldest entry; pop with a count larger than the stack
//! empties it. xterm ctlseqs XTMODKEYS / XTQMODKEYS / `CSI > Ps n` for
//! modifyOtherKeys (resource 4); other resources are not implemented and are
//! ignored.
//!
//! Choices where the sources are silent:
//! - A pop count of 0 and a `CSI =` mode of 0 read as their defaults (1),
//!   the ECMA-48 convention for numeric parameters.
//! - `CSI =` on an empty stack creates the current entry (the flags were 0);
//!   a later pop removes it again.
//! - `CSI =` with a mode other than 1, 2 or 3 is ignored.
//! - Flag values are masked to the five defined bits.

use super::TermState;
use super::state::{LastMouseReport, MousePosition};
use crate::event::Event;
use crate::input::{KittyKeyboardFlags, MouseEncoding, MouseEvent, MouseEventKind, MouseTracking};
use crate::parser::Csi;

/// xterm's modifyOtherKeys resource number in XTMODKEYS and friends.
const MODIFY_OTHER_KEYS: u16 = 4;
/// Highest modifyOtherKeys level the encoders define (spec 9).
const MODIFY_OTHER_KEYS_MAX: u16 = 2;

/// The value of top-level parameter `n` (sub-parameters introduced by `:`
/// belong to the parameter before them and are skipped), or `None` when it
/// is empty or missing.
fn top_param(csi: &Csi<'_>, n: usize) -> Option<u16> {
    csi.params
        .groups()
        .nth(n)
        .and_then(|(i, _)| csi.params.get(i))
}

/// A flag value masked to the defined bits.
fn mask_flags(v: u16) -> KittyKeyboardFlags {
    KittyKeyboardFlags(u8::try_from(v & u16::from(KittyKeyboardFlags::ALL.0)).unwrap_or(0))
}

impl TermState {
    /// The active screen's effective Kitty flags (the top of its stack, or 0).
    fn kitty_flags(&self) -> KittyKeyboardFlags {
        self.kitty
            .get(self.screen_index())
            .and_then(|s| s.last())
            .copied()
            .unwrap_or_default()
    }

    /// Runs `f` on the active screen's stack, then emits
    /// `InputModesChanged` if the effective flags changed.
    fn kitty_edit(&mut self, f: impl FnOnce(&mut Vec<KittyKeyboardFlags>, usize)) {
        let before = self.kitty_flags();
        let depth = self.config.limits.kitty_keyboard_stack_depth.max(1);
        let i = self.screen_index();
        if let Some(stack) = self.kitty.get_mut(i) {
            f(stack, depth);
        }
        if self.kitty_flags() != before {
            self.emit(Event::InputModesChanged);
        }
    }

    /// Queues `CSI body`, 8-bit after S8C1T (as `reports.rs` does).
    fn reply_csi(&mut self, body: &str) {
        let mut out = String::with_capacity(body.len() + 2);
        out.push_str(if self.reply_c1 { "\u{9b}" } else { "\x1b[" });
        out.push_str(body);
        self.reply(out.as_bytes());
    }

    /// `CSI ? u`: reply `CSI ? flags u` (Kitty PE, "query the terminal for
    /// the current values of the flags").
    pub(super) fn kitty_query(&mut self, csi: &Csi<'_>) {
        let _ = csi;
        let body = format!("?{}u", self.kitty_flags().0);
        self.reply_csi(&body);
    }

    /// `CSI > flags u`: push ("if flags omitted default to zero"); a push
    /// onto a full stack evicts the oldest entry.
    pub(super) fn kitty_push(&mut self, csi: &Csi<'_>) {
        let flags = mask_flags(top_param(csi, 0).unwrap_or(0));
        self.kitty_edit(|stack, depth| {
            if stack.len() >= depth {
                let excess = stack.len() + 1 - depth;
                stack.drain(..excess);
            }
            stack.push(flags);
        });
    }

    /// `CSI < n u`: pop n entries ("defaulting to 1"); a count at least the
    /// stack size empties it, which resets all flags.
    pub(super) fn kitty_pop(&mut self, csi: &Csi<'_>) {
        let n = usize::from(csi.params.nonzero_or(0, 1));
        self.kitty_edit(|stack, _| stack.truncate(stack.len().saturating_sub(n)));
    }

    /// `CSI = flags ; mode u`: mode 1 (default) sets, 2 ORs, 3 AND-NOTs the
    /// top entry.
    pub(super) fn kitty_set(&mut self, csi: &Csi<'_>) {
        let flags = mask_flags(top_param(csi, 0).unwrap_or(0)).0;
        let op: fn(u8, u8) -> u8 = match top_param(csi, 1).unwrap_or(0) {
            0 | 1 => |_, f| f,
            2 => |cur, f| cur | f,
            3 => |cur, f| cur & !f,
            _ => return,
        };
        self.kitty_edit(|stack, _| {
            if let Some(top) = stack.last_mut() {
                top.0 = op(top.0, flags);
            } else {
                let v = op(0, flags);
                if v != 0 {
                    stack.push(KittyKeyboardFlags(v));
                }
            }
        });
    }

    /// Stores a modifyOtherKeys level, emitting `InputModesChanged` on change.
    fn set_modify_other_keys(&mut self, level: u16) {
        let level = u8::try_from(level.min(MODIFY_OTHER_KEYS_MAX)).unwrap_or(0);
        if self.modify_other_keys != level {
            self.modify_other_keys = level;
            self.emit(Event::InputModesChanged);
        }
    }

    /// XTMODKEYS (`CSI > Pp ; Pv m`, ctlseqs): only resource 4
    /// (modifyOtherKeys) is honoured; the level is clamped to 0..=2. "If the
    /// second parameter is omitted, the resource is reset to its initial
    /// value"; "If no parameters are given, all resources are reset".
    pub(super) fn xtmodkeys(&mut self, csi: &Csi<'_>) {
        if csi.params.is_empty() {
            self.set_modify_other_keys(0);
            return;
        }
        if top_param(csi, 0) == Some(MODIFY_OTHER_KEYS) {
            self.set_modify_other_keys(top_param(csi, 1).unwrap_or(0));
        }
    }

    /// `CSI > Ps n` (ctlseqs "Disable key modifier options"): resource value
    /// -1, which for modifyOtherKeys means off. "If the parameter is omitted,
    /// modifyFunctionKeys is disabled", which vt-core does not implement.
    pub(super) fn xtmodkeys_reset(&mut self, csi: &Csi<'_>) {
        if top_param(csi, 0) == Some(MODIFY_OTHER_KEYS) {
            self.set_modify_other_keys(0);
        }
    }

    /// XTQMODKEYS (`CSI ? Pp m`): the reply "is formatted as an XTMODKEYS
    /// control sequence", `CSI > 4 ; Pv m`. Other resources get no reply.
    pub(super) fn xtqmodkeys(&mut self, csi: &Csi<'_>) {
        if top_param(csi, 0) == Some(MODIFY_OTHER_KEYS) {
            let body = format!(">{MODIFY_OTHER_KEYS};{}m", self.modify_other_keys);
            self.reply_csi(&body);
        }
    }

    /// Encodes a mouse event, dropping motion to the position of the last
    /// report (ctlseqs "Button-event tracking": "Motion events are reported
    /// only if the mouse pointer has moved to a different character cell";
    /// under SGR-Pixels, 1016, the position is the pixel). Presses and
    /// releases are always encoded and also update the remembered position.
    pub(super) fn encode_mouse(&mut self, event: &MouseEvent, out: &mut Vec<u8>) -> bool {
        let modes = self.input_modes();
        if modes.mouse_tracking == MouseTracking::Off {
            self.last_mouse = None;
            return crate::input::encode_mouse(event, &modes, out);
        }
        let position = if modes.mouse_encoding == MouseEncoding::SgrPixels {
            MousePosition::Pixel(event.pixel.0, event.pixel.1)
        } else {
            MousePosition::Cell(event.col, event.row)
        };
        let report = LastMouseReport {
            tracking: modes.mouse_tracking,
            encoding: modes.mouse_encoding,
            position,
        };
        if event.kind == MouseEventKind::Motion && self.last_mouse == Some(report) {
            return false;
        }
        let wrote = crate::input::encode_mouse(event, &modes, out);
        if wrote {
            self.last_mouse = Some(report);
        }
        wrote
    }
}

#[cfg(test)]
mod tests {
    //! Behaviour that needs state the public API cannot set yet (the
    //! alternate screen and DECSET modes are WP-term-b stubs in this
    //! branch). Each case mirrors an `#[ignore]`d test in
    //! `tests/term_keyboard.rs` or `tests/input_terminal.rs`.

    use crate::grid::{Grid, Screen};
    use crate::input::{
        Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, MouseButton, MouseEvent, MouseEventKind,
        NamedKey,
    };
    use crate::term::Mode;
    use crate::{Config, Size, Terminal};

    fn term() -> Terminal {
        Terminal::new(Config {
            size: Size::new(80, 24),
            ..Config::default()
        })
    }

    /// Switches the active screen without WP-term-b's DECSET 1049.
    fn switch(t: &mut Terminal, screen: Screen) {
        if screen == Screen::Alternate && t.state.alternate.is_none() {
            t.state.alternate = Some(Grid::new(Screen::Alternate, t.size()));
        }
        t.state.active = screen;
    }

    /// Sets a DEC mode the way the DECSET handler will.
    fn dec(t: &mut Terminal, mode: u16, on: bool) {
        t.state.modes.set(Mode::Dec(mode), on);
        t.state.mouse_mode_changed(mode, on);
    }

    fn named(k: NamedKey) -> KeyEvent {
        KeyEvent {
            key: Key::Named(k),
            mods: Modifiers(0),
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        }
    }

    fn key(t: &Terminal, e: &KeyEvent) -> Vec<u8> {
        let mut out = Vec::new();
        t.encode_key(e, &mut out);
        out
    }

    fn flags(t: &Terminal) -> u8 {
        t.input_modes().kitty.0
    }

    fn mouse(
        t: &mut Terminal,
        kind: MouseEventKind,
        button: Option<MouseButton>,
        col: u16,
        pixel: (u32, u32),
    ) -> Vec<u8> {
        let e = MouseEvent {
            kind,
            button,
            col,
            row: 0,
            pixel,
            mods: Modifiers(0),
        };
        let mut out = Vec::new();
        let wrote = t.encode_mouse(&e, &mut out);
        assert_eq!(wrote, !out.is_empty());
        out
    }

    #[test]
    fn screens_have_separate_stacks() {
        // Kitty PE: "Terminals must maintain separate stacks for the main
        // and alternate screens."
        let mut t = term();
        t.advance(b"\x1b[>1u");
        switch(&mut t, Screen::Alternate);
        assert_eq!(flags(&t), 0, "alternate stack starts empty");
        t.advance(b"\x1b[>4u\x1b[=8;2u");
        assert_eq!(flags(&t), 12);
        let mut r = Vec::new();
        t.advance(b"\x1b[?u");
        t.take_replies(&mut r);
        assert_eq!(r, b"\x1b[?12u");
        switch(&mut t, Screen::Primary);
        assert_eq!(flags(&t), 1, "primary stack untouched");
        switch(&mut t, Screen::Alternate);
        assert_eq!(flags(&t), 12, "alternate stack kept");
        t.advance(b"\x1b[<99u");
        assert_eq!(flags(&t), 0);
        switch(&mut t, Screen::Primary);
        assert_eq!(flags(&t), 1, "emptying the alternate leaves the primary");
    }

    #[test]
    fn overflow_on_one_screen_leaves_the_other() {
        let mut t = term();
        t.advance(b"\x1b[>3u");
        switch(&mut t, Screen::Alternate);
        for _ in 0..40 {
            t.advance(b"\x1b[>5u");
        }
        assert_eq!(t.state.kitty[1].len(), 16);
        assert_eq!(t.state.kitty[0].len(), 1);
    }

    #[test]
    fn kitty_flags_follow_the_active_screen() {
        let mut t = term();
        t.advance(b"\x1b[>1u");
        switch(&mut t, Screen::Alternate);
        assert_eq!(key(&t, &named(NamedKey::Escape)), b"\x1b");
        t.advance(b"\x1b[>1u");
        assert_eq!(key(&t, &named(NamedKey::Escape)), b"\x1b[27u");
        t.advance(b"\x1b[<u");
        switch(&mut t, Screen::Primary);
        assert_eq!(key(&t, &named(NamedKey::Escape)), b"\x1b[27u");
    }

    #[test]
    fn application_cursor_keys() {
        let mut t = term();
        dec(&mut t, 1, true);
        assert_eq!(key(&t, &named(NamedKey::Up)), b"\x1bOA");
        dec(&mut t, 1, false);
        assert_eq!(key(&t, &named(NamedKey::Up)), b"\x1b[A");
    }

    #[test]
    fn keypad_application() {
        let mut t = term();
        let k5 = named(NamedKey::Keypad(KeypadKey::Digit(5)));
        dec(&mut t, 66, true);
        assert_eq!(key(&t, &k5), b"\x1bOu");
        dec(&mut t, 66, false);
        assert_eq!(key(&t, &k5), b"5");
    }

    #[test]
    fn bracketed_paste_and_focus() {
        let mut t = term();
        dec(&mut t, 2004, true);
        dec(&mut t, 1004, true);
        let mut out = Vec::new();
        t.encode_paste("x\x1b[201~y", &mut out);
        assert_eq!(out, b"\x1b[200~x[201~y\x1b[201~");
        out.clear();
        assert!(t.encode_focus(false, &mut out));
        assert_eq!(out, b"\x1b[O");
    }

    #[test]
    fn motion_in_the_same_cell_is_reported_once() {
        use MouseEventKind::{Motion, Press, Release};
        let mut t = term();
        dec(&mut t, 1002, true);
        dec(&mut t, 1006, true);
        let l = Some(MouseButton::Left);
        assert_eq!(mouse(&mut t, Press, l, 3, (0, 0)), b"\x1b[<0;4;1M");
        assert_eq!(mouse(&mut t, Motion, l, 3, (0, 0)), b"", "press cell");
        assert_eq!(mouse(&mut t, Motion, l, 4, (0, 0)), b"\x1b[<32;5;1M");
        assert_eq!(mouse(&mut t, Motion, l, 4, (0, 0)), b"");
        assert_eq!(mouse(&mut t, Press, l, 4, (0, 0)), b"\x1b[<0;5;1M");
        assert_eq!(mouse(&mut t, Release, l, 4, (0, 0)), b"\x1b[<0;5;1m");
        // Motion without a button is not reported in 1002: no memory update.
        assert_eq!(mouse(&mut t, Motion, None, 6, (0, 0)), b"");
        assert_eq!(mouse(&mut t, Motion, l, 6, (0, 0)), b"\x1b[<32;7;1M");
        // A tracking change forgets the last cell.
        dec(&mut t, 1003, true);
        assert_eq!(mouse(&mut t, Motion, None, 6, (0, 0)), b"\x1b[<35;7;1M");
        // So does an encoding change, even to and from the same mode.
        dec(&mut t, 1006, false);
        dec(&mut t, 1006, true);
        assert_eq!(mouse(&mut t, Motion, None, 6, (0, 0)), b"\x1b[<35;7;1M");
        assert_eq!(mouse(&mut t, Motion, None, 6, (0, 0)), b"");
    }

    #[test]
    fn tracking_off_and_on_again_reports_afresh() {
        use MouseEventKind::Motion;
        let mut t = term();
        dec(&mut t, 1003, true);
        assert!(!mouse(&mut t, Motion, None, 2, (0, 0)).is_empty());
        dec(&mut t, 1003, false);
        assert_eq!(mouse(&mut t, Motion, None, 2, (0, 0)), b"");
        dec(&mut t, 1003, true);
        assert!(!mouse(&mut t, Motion, None, 2, (0, 0)).is_empty());
    }

    #[test]
    fn ris_forgets_the_last_cell() {
        use MouseEventKind::Motion;
        let mut t = term();
        dec(&mut t, 1003, true);
        assert!(!mouse(&mut t, Motion, None, 2, (0, 0)).is_empty());
        t.advance(b"\x1bc");
        assert_eq!(mouse(&mut t, Motion, None, 2, (0, 0)), b"", "tracking off");
        dec(&mut t, 1003, true);
        assert!(!mouse(&mut t, Motion, None, 2, (0, 0)).is_empty());
    }

    #[test]
    fn sgr_pixels_reports_every_pixel_change() {
        use MouseEventKind::Motion;
        let mut t = term();
        dec(&mut t, 1003, true);
        dec(&mut t, 1006, true);
        dec(&mut t, 1016, true);
        assert_eq!(mouse(&mut t, Motion, None, 0, (5, 7)), b"\x1b[<35;6;8M");
        assert_eq!(mouse(&mut t, Motion, None, 0, (5, 7)), b"");
        assert_eq!(
            mouse(&mut t, Motion, None, 0, (6, 7)),
            b"\x1b[<35;7;8M",
            "same cell, new pixel"
        );
        // Leaving 1016 (back to 1006) compares cells again.
        dec(&mut t, 1016, false);
        assert_eq!(mouse(&mut t, Motion, None, 0, (9, 9)), b"\x1b[<35;1;1M");
        assert_eq!(mouse(&mut t, Motion, None, 0, (1, 1)), b"");
    }

    #[test]
    fn undeliverable_report_does_not_update_memory() {
        // Default encoding cannot carry columns above 223 (spec 9).
        use MouseEventKind::Motion;
        let mut t = Terminal::new(Config {
            size: Size::new(400, 4),
            ..Config::default()
        });
        dec(&mut t, 1003, true);
        assert!(!mouse(&mut t, Motion, None, 5, (0, 0)).is_empty());
        assert_eq!(mouse(&mut t, Motion, None, 300, (0, 0)), b"");
        assert_eq!(mouse(&mut t, Motion, None, 5, (0, 0)), b"", "still cell 5");
    }
}
