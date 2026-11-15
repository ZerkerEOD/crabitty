//! Device reports. Owned by WP-term-a. All replies go through
//! `TermState::reply` (capped, suppressed for mirrors) and use 7-bit
//! controls unless S8C1T is in force.

use std::fmt::Write as _;

use super::{Mode, TermState};
use crate::grid::CellFlags;
use crate::parser::Csi;

/// Which introducer a reply starts with.
#[derive(Clone, Copy)]
enum Intro {
    Csi,
    Dcs,
}

impl TermState {
    /// Queues `body` framed by CSI or DCS (and ST for DCS), in 7-bit or,
    /// after S8C1T, UTF-8 encoded 8-bit controls (ECMA-48 5.3).
    fn reply_framed(&mut self, intro: Intro, body: &str) {
        let mut out = String::with_capacity(body.len() + 6);
        match (intro, self.reply_c1) {
            (Intro::Csi, false) => out.push_str("\x1b["),
            (Intro::Csi, true) => out.push('\u{9b}'),
            (Intro::Dcs, false) => out.push_str("\x1bP"),
            (Intro::Dcs, true) => out.push('\u{90}'),
        }
        out.push_str(body);
        if matches!(intro, Intro::Dcs) {
            out.push_str(if self.reply_c1 { "\u{9c}" } else { "\x1b\\" });
        }
        self.reply(out.as_bytes());
    }

    fn reply_da1(&mut self) {
        let body = format!("?{}c", self.config.identity.da1);
        self.reply_framed(Intro::Csi, &body);
    }

    /// DECID (`ESC Z`): answered like DA1 (VT510, DECID).
    pub(super) fn decid(&mut self) {
        self.reply_da1();
    }

    /// S7C1T (`ESC SP F`): replies use 7-bit controls.
    pub(super) fn s7c1t(&mut self) {
        self.reply_c1 = false;
    }

    /// S8C1T (`ESC SP G`): replies use 8-bit C1 controls, UTF-8 encoded.
    ///
    /// Only under `C1Policy::Execute`: an engine that ignores C1 on input
    /// (the default) cannot be talking to a host that uses 8-bit controls,
    /// and 8-bit replies would desynchronise a 7-bit host's reply parser.
    pub(super) fn s8c1t(&mut self) {
        if self.config.c1 == crate::config::C1Policy::Execute {
            self.reply_c1 = true;
        }
    }

    /// The cursor position as reported by CPR: 1-based, relative to the
    /// top/left margins under DECOM (DEC STD 070, CPR).
    fn report_pos(&self) -> (u16, u16) {
        let (mut row, mut col) = (self.cursor.row, self.cursor.col);
        if self.origin() {
            let r = self.region();
            row = row.saturating_sub(r.top);
            col = col.saturating_sub(r.left);
        }
        (row + 1, col + 1)
    }

    /// DA1 (`CSI c`, `CSI 0 c`): `CSI ? <Config.identity.da1> c`.
    pub(super) fn da1(&mut self, csi: &Csi<'_>) {
        if csi.params.get(0).unwrap_or(0) == 0 {
            self.reply_da1();
        }
    }

    /// DA2 (`CSI > c`): `CSI > <identity.da2> c`.
    pub(super) fn da2(&mut self, csi: &Csi<'_>) {
        if csi.params.get(0).unwrap_or(0) == 0 {
            let body = format!(">{}c", self.config.identity.da2);
            self.reply_framed(Intro::Csi, &body);
        }
    }

    /// DA3 (`CSI = c`): `DCS ! | unit-id ST` (VT510, DECRPTUI).
    pub(super) fn da3(&mut self, csi: &Csi<'_>) {
        if csi.params.get(0).unwrap_or(0) == 0 {
            let body = format!("!|{}", self.config.identity.da3_unit_id);
            self.reply_framed(Intro::Dcs, &body);
        }
    }

    /// DSR (ECMA-48 8.3.35): 5 status (`CSI 0 n`, no malfunction), 6 CPR
    /// (`CSI r ; c R`, honouring DECOM). Other values get no reply.
    pub(super) fn dsr(&mut self, csi: &Csi<'_>) {
        match csi.params.get(0) {
            Some(5) => self.reply_framed(Intro::Csi, "0n"),
            Some(6) => {
                let (r, c) = self.report_pos();
                self.reply_framed(Intro::Csi, &format!("{r};{c}R"));
            }
            _ => {}
        }
    }

    /// DEC DSR (`CSI ? Ps n`, VT510 and xterm ctlseqs): 6 DECXCPR, 15
    /// printer, 25 UDK, 26 keyboard, 55/56 locator, 62 macro space, 63
    /// memory checksum, 75 data integrity, 85 multi-session; unknown values
    /// get no reply.
    pub(super) fn dsr_private(&mut self, csi: &Csi<'_>) {
        let body = match csi.params.get(0) {
            Some(6) => {
                // DECXCPR with the page, as the VT510 reports it (VT510
                // DECXCPR: "CSI Pl ; Pc ; Pp R"; vt-core has one page, 1),
                // keeping the `?` that xterm ctlseqs and programs expect
                // (ctlseqs: "CSI ? r ; c R", assuming page 1).
                let (r, c) = self.report_pos();
                format!("?{r};{c};1R")
            }
            // No printer.
            Some(15) => "?13n".into(),
            // UDKs are not supported: locked.
            Some(25) => "?21n".into(),
            // North American keyboard, ready, LK201 (xterm's answer).
            Some(26) => "?27;1;0;0n".into(),
            // No DEC locator.
            Some(53 | 55) => "?53n".into(),
            Some(56) => "?57;0n".into(),
            // DECMSR: no macro space.
            Some(62) => "0*{".into(),
            Some(63) => {
                let id = csi.params.get(1).unwrap_or(0);
                self.reply_framed(Intro::Dcs, &format!("{id}!~0000"));
                return;
            }
            Some(75) => "?70n".into(),
            Some(85) => "?83n".into(),
            _ => return,
        };
        self.reply_framed(Intro::Csi, &body);
    }

    /// DECRQM is a VT300 function (xterm ctlseqs, DECRQM: "For VT300 and
    /// up, reply DECRPM is ..."): at conformance levels 1 and 2 (DECSCL 61,
    /// 62) it is not answered.
    fn decrqm_available(&self) -> bool {
        self.conformance_level >= 63
    }

    /// DECRQM for ANSI modes (`CSI Ps $ p`): `CSI Ps ; Pm $ y`.
    pub(super) fn decrqm_ansi(&mut self, csi: &Csi<'_>) {
        if !self.decrqm_available() {
            return;
        }
        let p = csi.params.get(0).unwrap_or(0);
        let v = self.modes.state(Mode::Ansi(p)).decrqm_value();
        self.reply_framed(Intro::Csi, &format!("{p};{v}$y"));
    }

    /// DECRQM for DEC private modes (`CSI ? Ps $ p`): `CSI ? Ps ; Pm $ y`.
    pub(super) fn decrqm_private(&mut self, csi: &Csi<'_>) {
        if !self.decrqm_available() {
            return;
        }
        let p = csi.params.get(0).unwrap_or(0);
        let v = self.modes.state(Mode::Dec(p)).decrqm_value();
        self.reply_framed(Intro::Csi, &format!("?{p};{v}$y"));
    }

    /// DECRQCRA (`CSI Pi;Pg;Pt;Pl;Pb;Pr * y`, VT420; xterm ctlseqs): only
    /// when `ReportPolicy::rectangle_checksum`; reply `DCS Pi ! ~ XXXX ST`.
    ///
    /// The rectangle is 1-based and inclusive, relative to the origin under
    /// DECOM, clamped to the screen; defaults are the whole screen. The
    /// checksum is the 16-bit negated sum of each cell's first code point
    /// masked to 8 bits (xterm's default XTCHECKSUM behaviour: negate,
    /// mask to 8 bits, ignore combining characters). Empty cells count as
    /// spaces; wide-character spacers count nothing.
    pub(super) fn decrqcra(&mut self, csi: &Csi<'_>) {
        if !self.config.reports.rectangle_checksum {
            return;
        }
        let p = csi.params;
        let id = p.get(0).unwrap_or(0);
        let (rows, cols) = (self.rows(), self.cols());
        let (oy, ox, maxy, maxx) = if self.origin() {
            let r = self.region();
            (r.top, r.left, r.bottom, r.right)
        } else {
            (0, 0, rows - 1, cols - 1)
        };
        let top = oy.saturating_add(p.nonzero_or(2, 1) - 1).min(maxy);
        let left = ox.saturating_add(p.nonzero_or(3, 1) - 1).min(maxx);
        let bottom = oy
            .saturating_add(p.nonzero_or(4, maxy - oy + 1) - 1)
            .min(maxy);
        let right = ox
            .saturating_add(p.nonzero_or(5, maxx - ox + 1) - 1)
            .min(maxx);
        let mut sum: u16 = 0;
        if top <= bottom && left <= right {
            let g = self.grid();
            for row in top..=bottom {
                for col in left..=right {
                    let Some(cell) = g.cell_at(row, col) else {
                        continue;
                    };
                    if cell.flags().contains(CellFlags::SPACER) {
                        continue;
                    }
                    let v = cell.ch().map_or(0x20, |c| (c as u32 & 0xFF) as u16);
                    sum = sum.wrapping_add(v);
                }
            }
        }
        let mut body = String::with_capacity(16);
        let _ = write!(body, "{id}!~{:04X}", sum.wrapping_neg());
        self.reply_framed(Intro::Dcs, &body);
    }

    /// XTVERSION (`CSI > q`): `DCS > | text ST`, only when
    /// `Identity::xtversion` is set.
    pub(super) fn xtversion(&mut self, csi: &Csi<'_>) {
        if csi.params.get(0).unwrap_or(0) != 0 || self.config.identity.xtversion.is_empty() {
            return;
        }
        let body = format!(">|{}", self.config.identity.xtversion);
        self.reply_framed(Intro::Dcs, &body);
    }
}
