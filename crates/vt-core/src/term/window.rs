//! XTWINOPS (`CSI Ps ; Ps ; Ps t`, xterm ctlseqs "Window manipulation").
//! Owned by WP-osc.
//!
//! Window manipulation (move, resize, iconify, raise, lower, maximise,
//! full-screen) is never performed: a program must not be able to move or
//! resize the user's window. Reports follow `ReportPolicy`. 22/23 push and
//! pop the title stack.

use super::TermState;
use crate::event::Event;
use crate::parser::{Csi, Terminator};

/// Which introducer a reply starts with (ECMA-48 5.3: `ESC [`, `ESC P`,
/// `ESC ]`, or their C1 forms after S8C1T).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReplyIntro {
    /// CSI; no terminator.
    Csi,
    /// DCS; terminated by ST.
    Dcs,
    /// OSC; terminated by ST, or BEL when the request used BEL.
    Osc(Terminator),
}

impl TermState {
    /// Queues one reply framed by `intro`, in 7-bit form, or in UTF-8 encoded
    /// 8-bit C1 form while S8C1T is in force (the same rule as the device
    /// reports in `reports.rs`). Goes through the capped reply buffer, so a
    /// reply is queued whole or not at all, and nothing in Mirror role.
    pub(super) fn reply_seq(&mut self, intro: ReplyIntro, body: &[u8]) {
        let c1 = self.reply_c1;
        let mut out = Vec::with_capacity(body.len() + 4);
        out.extend_from_slice(match (intro, c1) {
            (ReplyIntro::Csi, false) => b"\x1b[",
            (ReplyIntro::Csi, true) => "\u{9b}".as_bytes(),
            (ReplyIntro::Dcs, false) => b"\x1bP",
            (ReplyIntro::Dcs, true) => "\u{90}".as_bytes(),
            (ReplyIntro::Osc(_), false) => b"\x1b]",
            (ReplyIntro::Osc(_), true) => "\u{9d}".as_bytes(),
        });
        out.extend_from_slice(body);
        match intro {
            ReplyIntro::Csi => {}
            ReplyIntro::Osc(Terminator::Bel) => out.push(0x07),
            ReplyIntro::Dcs | ReplyIntro::Osc(Terminator::St) => {
                out.extend_from_slice(if c1 { "\u{9c}".as_bytes() } else { b"\x1b\\" });
            }
        }
        self.reply(&out);
    }

    /// XTWINOPS. Only the reports (14, 16, 18, 19, 20, 21) and the title
    /// stack (22, 23) do anything; every other operation is ignored.
    pub(super) fn xtwinops(&mut self, csi: &Csi<'_>) {
        let p = csi.params;
        match p.get(0) {
            Some(op @ (14 | 16 | 18 | 19)) => self.size_report(op),
            Some(20) => self.title_report(true),
            Some(21) => self.title_report(false),
            Some(22) => self.push_title(p.get(1).unwrap_or(0)),
            Some(23) => self.pop_title(p.get(1).unwrap_or(0)),
            // 1-13 and 24+ (DECSLPP) act on the window: never performed.
            _ => {}
        }
    }

    /// XTWINOPS 20 (`OSC L label ST`) and 21 (`OSC l title ST`). Off unless
    /// `ReportPolicy::title_report`: echoing a title into the input stream
    /// lets a program type text the user did not (spec "Reports"). The
    /// stored titles are already capped and free of control characters.
    fn title_report(&mut self, icon: bool) {
        if !self.config.reports.title_report {
            return;
        }
        let (code, text) = if icon {
            (b'L', &self.icon_title)
        } else {
            (b'l', &self.title)
        };
        let mut body = Vec::with_capacity(text.len() + 1);
        body.push(code);
        body.extend_from_slice(text.as_bytes());
        self.reply_seq(ReplyIntro::Osc(Terminator::St), &body);
    }

    /// XTWINOPS 22 (`CSI 22 ; Ps t`): push the titles on the stack. Ps 0
    /// both, 1 icon title, 2 window title (xterm ctlseqs). Each entry holds
    /// both titles; Ps only selects what the matching pop restores. A push
    /// onto a full stack drops the oldest entry (spec "Titles"). Other Ps
    /// values are ignored.
    fn push_title(&mut self, which: u16) {
        if which > 2 {
            return;
        }
        let depth = self.config.limits.title_stack_depth;
        if depth == 0 {
            return;
        }
        while self.title_stack.len() >= depth {
            self.title_stack.remove(0);
        }
        self.title_stack
            .push((self.title.clone(), self.icon_title.clone()));
    }

    /// XTWINOPS 23 (`CSI 23 ; Ps t`): pop the stack, restoring both titles
    /// (Ps 0), the icon title (1) or the window title (2). An empty stack
    /// changes nothing.
    fn pop_title(&mut self, which: u16) {
        if which > 2 {
            return;
        }
        let Some((title, icon)) = self.title_stack.pop() else {
            return;
        };
        if which != 1 {
            self.title = title;
            self.emit(Event::TitleChanged);
        }
        if which != 2 {
            self.icon_title = icon;
            self.emit(Event::IconTitleChanged);
        }
    }

    /// Size reports (xterm ctlseqs):
    ///
    /// - 14 (and `14;2`): text area in pixels, `CSI 4 ; height ; width t`;
    /// - 16: cell size in pixels, `CSI 6 ; height ; width t`;
    /// - 18: text area in characters, `CSI 8 ; rows ; cols t`;
    /// - 19: screen size in characters, `CSI 9 ; rows ; cols t`.
    ///
    /// The engine knows no window or screen beyond the grid, so 14 and 14;2
    /// both report the text area, and 19 reports the grid size. The pixel
    /// sizes come from `Config::cell_pixels`; while that is unknown (0, 0)
    /// they answer zeros (as `Config::cell_pixels` documents) rather than
    /// staying silent, so a program waiting for the reply does not hang.
    /// Off when `ReportPolicy::size_report` is false.
    fn size_report(&mut self, op: u16) {
        if !self.config.reports.size_report {
            return;
        }
        let (rows, cols) = (u32::from(self.rows()), u32::from(self.cols()));
        let (cw, ch) = self.config.cell_pixels;
        let (cw, ch) = (u32::from(cw), u32::from(ch));
        let (code, a, b) = match op {
            14 => (4, rows * ch, cols * cw),
            16 => (6, ch, cw),
            18 => (8, rows, cols),
            _ => (9, rows, cols),
        };
        self.reply_seq(ReplyIntro::Csi, format!("{code};{a};{b}t").as_bytes());
    }
}
