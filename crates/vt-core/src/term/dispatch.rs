//! The route table: parser actions to handlers. Integration-owned; every
//! Phase 1 sequence has its route here, so work packages only edit their own
//! handler files.
//!
//! Sequence names and forms: ECMA-48 (5th edition) chapter 8, DEC STD 070,
//! the VT510 programmer reference, and xterm ctlseqs.

use super::TermState;
use crate::parser::{Csi, Dcs, Osc, ParserMode, Perform, StringKind};

impl Perform for TermState {
    #[inline]
    fn track(&mut self, after: usize, ground: usize) {
        self.capture.after = after;
        self.capture.ground = ground;
    }

    fn print(&mut self, c: char) {
        self.print_char(c);
    }

    fn print_ascii(&mut self, bytes: &[u8]) {
        self.print_ascii_run(bytes);
    }

    fn print_chars(&mut self, chars: &[char]) {
        self.print_char_run(chars);
    }

    fn execute(&mut self, control: u8) {
        self.execute_control(control);
    }

    fn csi_dispatch(&mut self, csi: &Csi<'_>) {
        if csi.params_truncated {
            self.stats.params_truncated += 1;
        }
        match (csi.private, csi.intermediates, csi.final_byte) {
            // ECMA-48 editing and cursor functions.
            (None, [], b'@') => self.ich(csi),
            (None, [], b'A') => self.cuu(csi),
            (None, [], b'B') => self.cud(csi),
            (None, [], b'C') => self.cuf(csi),
            (None, [], b'D') => self.cub(csi),
            (None, [], b'E') => self.cnl(csi),
            (None, [], b'F') => self.cpl(csi),
            (None, [], b'G' | b'`') => self.cha(csi),
            (None, [], b'H' | b'f') => self.cup(csi),
            (None, [], b'I') => self.cht(csi),
            (None, [], b'J') => self.ed(csi),
            (None, [], b'K') => self.el(csi),
            (None, [], b'L') => self.il(csi),
            (None, [], b'M') => self.dl(csi),
            (None, [], b'P') => self.dch(csi),
            (None, [], b'S') => self.su(csi),
            (None, [], b'T') => self.sd(csi),
            (None, [], b'X') => self.ech(csi),
            (None, [], b'Z') => self.cbt(csi),
            (None, [], b'a') => self.hpr(csi),
            (None, [], b'b') => self.rep(csi),
            (None, [], b'c') => self.da1(csi),
            (None, [], b'd') => self.vpa(csi),
            (None, [], b'e') => self.vpr(csi),
            (None, [], b'g') => self.tbc(csi),
            (None, [], b'h') => self.sm(csi),
            (None, [], b'l') => self.rm(csi),
            (None, [], b'm') => self.sgr(csi),
            (None, [], b'n') => self.dsr(csi),
            (None, [], b'r') => self.decstbm(csi),
            // DECSLRM when DECLRMM is set, else SCOSC (xterm ctlseqs).
            (None, [], b's') => self.decslrm_or_scosc(csi),
            (None, [], b't') => self.xtwinops(csi),
            (None, [], b'u') => self.scorc(csi),
            (None, [b' '], b'@') => self.sl(csi),
            (None, [b' '], b'A') => self.sr(csi),
            (None, [b' '], b'q') => self.decscusr(csi),
            (None, [b'!'], b'p') => self.decstr(csi),
            (None, [b'"'], b'p') => self.decscl(csi),
            (None, [b'"'], b'q') => self.decsca(csi),
            (None, [b'$'], b'p') => self.decrqm_ansi(csi),
            (None, [b'$'], b'r') => self.deccara(csi),
            (None, [b'$'], b't') => self.decrara(csi),
            (None, [b'$'], b'v') => self.deccra(csi),
            (None, [b'$'], b'x') => self.decfra(csi),
            (None, [b'$'], b'z') => self.decera(csi),
            (None, [b'$'], b'{') => self.decsera(csi),
            (None, [b'*'], b'x') => self.decsace(csi),
            (None, [b'*'], b'y') => self.decrqcra(csi),
            (None, [b'\''], b'}') => self.decic(csi),
            (None, [b'\''], b'~') => self.decdc(csi),
            // DEC private.
            (Some(b'?'), [], b'h') => self.decset(csi),
            (Some(b'?'), [], b'l') => self.decrst(csi),
            (Some(b'?'), [], b'J') => self.decsed(csi),
            (Some(b'?'), [], b'K') => self.decsel(csi),
            (Some(b'?'), [], b'n') => self.dsr_private(csi),
            (Some(b'?'), [], b's') => self.xtsave(csi),
            (Some(b'?'), [], b'r') => self.xtrestore(csi),
            (Some(b'?'), [], b'u') => self.kitty_query(csi),
            (Some(b'?'), [], b'm') => self.xtqmodkeys(csi),
            (Some(b'?'), [b'$'], b'p') => self.decrqm_private(csi),
            (Some(b'>'), [], b'c') => self.da2(csi),
            (Some(b'>'), [], b'm') => self.xtmodkeys(csi),
            (Some(b'>'), [], b'n') => self.xtmodkeys_reset(csi),
            (Some(b'>'), [], b'q') => self.xtversion(csi),
            (Some(b'>'), [], b'u') => self.kitty_push(csi),
            (Some(b'<'), [], b'u') => self.kitty_pop(csi),
            (Some(b'='), [], b'c') => self.da3(csi),
            (Some(b'='), [], b'u') => self.kitty_set(csi),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], final_byte: u8) {
        if self.modes.get(super::Mode::Dec(2)) {
            self.esc_ansi(intermediates, final_byte);
        } else {
            self.esc_vt52(final_byte);
        }
    }

    fn osc_dispatch(&mut self, osc: &Osc<'_>) {
        self.osc(osc);
    }

    fn dcs_hook(&mut self, dcs: &Dcs<'_>) {
        self.dcs_start(dcs);
    }

    fn dcs_put(&mut self, data: &[u8]) {
        self.dcs_data(data);
    }

    fn dcs_unhook(&mut self, aborted: bool) {
        self.dcs_end(aborted);
    }

    fn string_dispatch(&mut self, kind: StringKind, payload: &[u8]) {
        // APC `G` is the Kitty graphics protocol (inline-images spec);
        // SOS, PM and every other APC are consumed and ignored.
        if kind == StringKind::Apc
            && let Some(body) = payload.strip_prefix(b"G")
        {
            self.graphics_apc(body);
        }
    }

    fn vt52_cursor_position(&mut self, line: u8, column: u8) {
        self.vt52_cup(line, column);
    }

    fn take_mode_request(&mut self) -> Option<ParserMode> {
        self.mode_request.take()
    }
}

impl TermState {
    /// ESC routes in ANSI mode (ECMA-48 5.3 Fe/Fs, ECMA-35 designations, DEC).
    fn esc_ansi(&mut self, intermediates: &[u8], final_byte: u8) {
        match (intermediates, final_byte) {
            ([], b'7') => self.decsc(),
            ([], b'8') => self.decrc(),
            ([], b'D') => self.ind(),
            ([], b'E') => self.nel(),
            ([], b'H') => self.hts(),
            ([], b'M') => self.ri(),
            ([], b'N') => self.single_shift(2),
            ([], b'O') => self.single_shift(3),
            ([], b'V') => self.spa(),
            ([], b'W') => self.epa(),
            ([], b'Z') => self.decid(),
            ([], b'c') => self.ris(),
            ([], b'6') => self.decbi(),
            ([], b'9') => self.decfi(),
            ([], b'=') => self.deckpam(),
            ([], b'>') => self.deckpnm(),
            ([], b'n') => self.locking_shift(2, false),
            ([], b'o') => self.locking_shift(3, false),
            ([], b'~') => self.locking_shift(1, true),
            ([], b'}') => self.locking_shift(2, true),
            ([], b'|') => self.locking_shift(3, true),
            // ST arriving alone, or ESC \ after an aborted string: no-op.
            ([], b'\\') => {}
            ([b'#'], b'3' | b'4' | b'5' | b'6') => self.line_attr(final_byte),
            ([b'#'], b'8') => self.decaln(),
            ([b' '], b'F') => self.s7c1t(),
            ([b' '], b'G') => self.s8c1t(),
            // ECMA-35 designations: ( ) * + for 94-sets into G0..G3,
            // - . / for 96-sets into G1..G3, optionally with a second
            // intermediate (for example `%5`).
            ([b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/', ..], _) => {
                self.designate(intermediates, final_byte);
            }
            // ESC % G / ESC % @: the engine is always UTF-8; accepted, ignored.
            ([b'%'], _) => {}
            _ => {}
        }
    }
}
