//! The list of programs that control the session (session-control 4.4),
//! as an overlay in the band above the status line: one line per program
//! in the core's words ([`row_text`]: how it connected, then its own
//! label, escaped, as its claim, then the rest the daemon measured), the
//! selected one highlighted and its measured details again on the last
//! line (a narrow terminal cuts the rows), and the disconnect key where
//! the client may manage the session.
//!
//! The rows are the list as it was when the overlay opened, each with its
//! control id. A list that changes while it is open is not shown in it
//! (the header says so), so the row a person selected is always the
//! program its id names: a disconnect can never reach another program.
//! Disconnecting takes two keys, `x` and then `y`; only the daemon's
//! answer says whether it was done.

use crabitty_core::session::ControlMember;
use crabitty_core::session::controls::{detail_text, row_text};
use crabitty_core::shown_time::ShownZone;
use crabitty_vt_core::input::{Key, KeyEvent, NamedKey};

use super::tray;

/// What a key did to the overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramsKey {
    /// It stays open.
    Stay,
    /// It closes, nothing asked.
    Close,
    /// It closes; the daemon is to be asked to disconnect this program.
    Disconnect(u64),
}

/// The overlay's state.
#[derive(Clone, Debug)]
pub struct Programs {
    /// Control id, line, details of each program.
    rows: Vec<(u64, String, String)>,
    sel: usize,
    top: usize,
    asking: bool,
    manage: bool,
    changed: bool,
}

impl Programs {
    /// The overlay over `list`; `manage`: the client may disconnect a
    /// program; times in `zone`. `None` for an empty list.
    #[must_use]
    pub fn new(list: &[ControlMember], manage: bool, zone: &ShownZone) -> Option<Self> {
        if list.is_empty() {
            return None;
        }
        Some(Self {
            rows: list
                .iter()
                .map(|m| (m.control, row_text(m, zone), detail_text(m, zone)))
                .collect(),
            sel: 0,
            top: 0,
            asking: false,
            manage,
            changed: false,
        })
    }

    /// The daemon sent another list while the overlay was open.
    pub fn list_changed(&mut self) {
        self.changed = true;
    }

    /// A key (`ch`: the character it types; `escape`: Escape, Ctrl+C or
    /// Ctrl+G).
    pub fn key(&mut self, ev: &KeyEvent, ch: Option<char>, escape: bool) -> ProgramsKey {
        if self.asking {
            return match ch {
                Some('y') => self
                    .rows
                    .get(self.sel)
                    .map_or(ProgramsKey::Close, |(id, _, _)| {
                        ProgramsKey::Disconnect(*id)
                    }),
                _ => {
                    // Anything else takes the question back.
                    self.asking = false;
                    ProgramsKey::Stay
                }
            };
        }
        match (&ev.key, ch) {
            (Key::Named(NamedKey::Up), _) | (_, Some('k')) => {
                self.sel = self.sel.saturating_sub(1);
                ProgramsKey::Stay
            }
            (Key::Named(NamedKey::Down), _) | (_, Some('j')) => {
                self.sel = (self.sel + 1).min(self.rows.len().saturating_sub(1));
                ProgramsKey::Stay
            }
            (_, Some('x')) if self.manage => {
                self.asking = true;
                ProgramsKey::Stay
            }
            _ if escape || ch == Some('q') => ProgramsKey::Close,
            _ => ProgramsKey::Stay,
        }
    }

    /// The status line's text while the overlay is open.
    #[must_use]
    pub fn banner(&self) -> String {
        if self.asking {
            return "disconnect the selected program from this session? (y/n)".to_owned();
        }
        let mut s = if self.manage {
            "programs in control: arrows select, x disconnects, Esc closes".to_owned()
        } else {
            "programs in control: this client may not disconnect them; Esc closes".to_owned()
        };
        if self.changed {
            s.push_str(" (the list changed: open it again to see it)");
        }
        s
    }

    /// The band: a header, at most `max - 2` rows around the selected
    /// one, and the selected one's details.
    pub fn band(&mut self, max: usize) -> tray::Band {
        let shown = max.saturating_sub(2).max(1);
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + shown {
            self.top = self.sel + 1 - shown;
        }
        let n = self.rows.len();
        let mut lines = vec![format!(
            " {} program{} controlling this session{}:",
            n,
            if n == 1 { "" } else { "s" },
            if self.top + shown < n || self.top > 0 {
                format!(
                    " (showing {} to {})",
                    self.top + 1,
                    (self.top + shown).min(n)
                )
            } else {
                String::new()
            }
        )];
        lines.extend(
            self.rows
                .iter()
                .skip(self.top)
                .take(shown)
                .map(|(_, line, _)| format!(" {line}")),
        );
        if let Some((_, _, detail)) = self.rows.get(self.sel) {
            lines.push(format!("   selected: {detail}"));
        }
        tray::Band {
            cards: vec![0; lines.len()],
            selected: Some(self.sel - self.top + 1),
            lines,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_core::session::{ControlTransport, Rights};
    use crabitty_vt_core::input::{KeyEventKind, Modifiers};

    fn program(control: u64, label: &str) -> ControlMember {
        ControlMember {
            control,
            label: label.into(),
            pid: Some(10),
            uid: None,
            transport: ControlTransport::Local,
            rights: Rights(Rights::READ_SCREEN),
            token: None,
            opened_ms: 0,
            writes: 0,
            last_write_ms: None,
            who: None,
        }
    }

    fn key(k: Key) -> KeyEvent {
        KeyEvent {
            key: k,
            mods: Modifiers::default(),
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        }
    }

    #[test]
    fn x_then_y_disconnects_the_selected_row() {
        let list = [program(5, "a"), program(6, "b")];
        let mut p = Programs::new(&list, true, &ShownZone::unread()).unwrap();
        let down = key(Key::Named(NamedKey::Down));
        assert_eq!(p.key(&down, None, false), ProgramsKey::Stay);
        let x = key(Key::Char('x'));
        assert_eq!(p.key(&x, Some('x'), false), ProgramsKey::Stay);
        assert!(p.banner().ends_with("(y/n)"));
        // Another key takes the question back.
        assert_eq!(p.key(&x, Some('n'), false), ProgramsKey::Stay);
        assert_eq!(p.key(&x, Some('y'), false), ProgramsKey::Stay);
        p.key(&x, Some('x'), false);
        assert_eq!(p.key(&x, Some('y'), false), ProgramsKey::Disconnect(6));
    }

    #[test]
    fn without_the_right_to_manage_there_is_no_disconnect_key() {
        let mut p = Programs::new(&[program(5, "a")], false, &ShownZone::unread()).unwrap();
        let x = key(Key::Char('x'));
        assert_eq!(p.key(&x, Some('x'), false), ProgramsKey::Stay);
        assert_eq!(p.key(&x, Some('y'), false), ProgramsKey::Stay);
        assert!(p.banner().contains("this client may not disconnect them"));
        assert_eq!(
            p.key(&key(Key::Named(NamedKey::Escape)), None, true),
            ProgramsKey::Close
        );
        assert!(Programs::new(&[], true, &ShownZone::unread()).is_none());
    }

    #[test]
    fn the_band_scrolls_to_the_selected_row() {
        let list: Vec<ControlMember> = (1..=10).map(|i| program(i, "p")).collect();
        let mut p = Programs::new(&list, true, &ShownZone::unread()).unwrap();
        let down = key(Key::Named(NamedKey::Down));
        for _ in 0..6 {
            p.key(&down, None, false);
        }
        let b = p.band(5);
        assert_eq!(b.lines.len(), 5);
        assert!(b.lines[0].contains("10 programs") && b.lines[0].contains("showing 5 to 7"));
        assert_eq!(b.selected, Some(3));
        assert!(b.lines[4].starts_with("   selected: may read the screen"));
        p.list_changed();
        assert!(p.banner().contains("the list changed"));
    }
}
