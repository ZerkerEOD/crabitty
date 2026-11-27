//! Toasts: one short line that confirms something the user (or a program)
//! just did, drawn over the window's content at the bottom centre.
//!
//! One shows at a time; a new one replaces it. It stays for
//! [`TerminalWindow::TOAST_TIME`] and then goes, with no animation and no
//! queue. A toast is only ever drawn: it takes no key and no click, hit
//! tests do not know it, and whatever is under it behaves as without it.
//! Its text is always one of this module's own strings, never text from
//! a program. The ones about another account in a shared session name
//! that account as the owner's sharing list does, and the session; both
//! are cleaned and cut here.
//!
//! Timing costs nothing while no toast shows: showing one asks for a
//! redraw, every frame that draws it reports its end in
//! [`RenderReport::wake_at`](super::RenderReport::wake_at), and the frame
//! drawn at or after that moment drops it. No wake is scheduled for it.
//!
//! `window.toasts = false` shows none.

use std::time::{Duration, Instant};

use crabitty_render::ChromeItem;

use super::TerminalWindow;
use crate::Host;
use crate::layout::Rect;
use crate::search::SearchBar;
use crate::session::{Role, RosterMember, RosterWho};

/// After the copy action, one line copied.
pub(super) const COPIED: &str = "Copied";
/// After a program's OSC 52 write that the policy allowed.
pub(super) const PROGRAM_COPIED: &str = "A program copied to the clipboard";
/// After the reload action, when the files loaded without a problem.
pub(super) const CONFIG_RELOADED: &str = "Config reloaded";

/// After an opacity action: the background opacity now, in percent.
pub(super) fn background(percent: u8) -> String {
    format!("Background {percent} %")
}

/// What the copy action says about `text`, the text it copied.
pub(super) fn copied(text: &str) -> String {
    match text.lines().count() {
        0 | 1 => COPIED.to_owned(),
        n => format!("Copied {n} lines"),
    }
}

/// What a toast says when another account came to the session `session`
/// or left it, between the rosters `before` and `after`: the last such
/// change, or `None` when there was none. Only other accounts count, never
/// the owner's own windows and devices.
pub(super) fn roster_change(
    before: &[RosterMember],
    after: &[RosterMember],
    session: &str,
) -> Option<String> {
    let others = |r: &[RosterMember]| -> Vec<(u64, String, Role)> {
        r.iter()
            .filter(|m| m.who == RosterWho::Account && !m.me)
            .map(|m| {
                let name = crate::notify::sanitize(&m.label, 32);
                (
                    m.client,
                    if name.is_empty() { "?".into() } else { name },
                    m.role,
                )
            })
            .collect()
    };
    let (was, is) = (others(before), others(after));
    let session = crate::notify::sanitize(session, 32);
    let session = if session.is_empty() {
        "this session".to_owned()
    } else {
        session
    };
    let mut said = None;
    for (id, name, role) in &is {
        if !was.iter().any(|(w, _, _)| w == id) {
            said = Some(match role {
                Role::ReadOnly => format!("{name} is now watching {session}"),
                Role::ReadWrite => format!("{name} can now type in {session}"),
            });
        }
    }
    for (id, name, _) in &was {
        if !is.iter().any(|(i, _, _)| i == id) {
            said = Some(format!("{name} left {session}"));
        }
    }
    said
}

/// What a toast says when programs began to control the session
/// `session` (the list of programs went from empty to not empty). Never
/// a program's own words.
pub(super) fn controls_began(session: &str) -> String {
    let session = crate::notify::sanitize(session, 32);
    if session.is_empty() {
        "A program now controls this session".to_owned()
    } else {
        format!("A program now controls {session}")
    }
}

/// The toast showing.
#[derive(Clone, Debug)]
pub(super) struct Toast {
    text: String,
    until: Instant,
}

fn overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

impl TerminalWindow {
    /// How long a toast shows (our choice: time to read a few words
    /// without it staying in the way).
    pub const TOAST_TIME: Duration = Duration::from_millis(1600);

    /// The toast's text, while one shows. A toast whose time is over is
    /// dropped by the next frame, so between that moment and the frame
    /// this still returns it.
    pub fn toast(&self) -> Option<&str> {
        self.toast.as_ref().map(|t| t.text.as_str())
    }

    /// Shows `text` for [`TOAST_TIME`](Self::TOAST_TIME) from `now`,
    /// replacing a toast that shows. Nothing with `window.toasts` off.
    pub(super) fn show_toast(&mut self, host: &mut dyn Host, text: String, now: Instant) {
        if !self.config.window.toasts {
            return;
        }
        self.toast = Some(Toast {
            text,
            until: now + Self::TOAST_TIME,
        });
        self.toast_changed = true;
        host.request_redraw();
    }

    /// Takes the toast away at once (its setting was turned off, or what
    /// it said is being done again).
    pub(super) fn clear_toast(&mut self) {
        if self.toast.take().is_some() {
            self.toast_changed = true;
        }
    }

    /// For the frame drawn at `now`: drops a toast whose time is over and
    /// returns when the one still showing ends.
    pub(super) fn toast_frame(&mut self, now: Instant) -> Option<Instant> {
        let until = self.toast.as_ref()?.until;
        if now >= until {
            self.clear_toast();
            return None;
        }
        Some(until)
    }

    /// The toast's box in the surface (`x, y, width, height`, physical
    /// pixels): bottom centre of the content, above the tray. `None`
    /// while no toast shows, in a window too small for it
    /// ([`chrome::toast_rect`](crate::chrome::toast_rect)), and where it
    /// would lie over a search bar.
    pub fn toast_rect(&self) -> Option<Rect> {
        let toast = self.toast.as_ref()?;
        let g = self.renderer.geometry();
        let pill = crate::chrome::toast_rect(
            self.content_bounds(),
            (u32::from(g.cell_width), u32::from(g.cell_height)),
            self.renderer.chrome_text_width(&toast.text),
        )?;
        if self.panes.values().any(|s| s.search.is_some()) {
            let m = self.overlay_metrics();
            let over_a_bar = self.visible_rects().into_iter().any(|(id, r)| {
                self.panes.get(&id).is_some_and(|s| s.search.is_some())
                    && overlap(
                        pill.map(|v| v as f32),
                        SearchBar::overlay_rect(r.map(|v| v as f32), &m),
                    )
            });
            if over_a_bar {
                return None;
            }
        }
        Some(pill)
    }

    /// The toast as overlay items; empty while none shows.
    pub(super) fn toast_items(&self) -> Vec<ChromeItem> {
        let (Some(toast), Some(pill)) = (self.toast.as_ref(), self.toast_rect()) else {
            return Vec::new();
        };
        let g = self.renderer.geometry();
        crate::chrome::toast_items(
            &toast.text,
            pill,
            u32::from(g.cell_width),
            &self.chrome_colors(),
            g.surface.scale.0,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(client: u64, label: &str, role: Role) -> RosterMember {
        RosterMember {
            client,
            me: false,
            who: RosterWho::Account,
            label: label.into(),
            role,
            focused: None,
            typing: false,
        }
    }

    #[test]
    fn another_account_coming_and_leaving_is_said() {
        let me = RosterMember {
            me: true,
            who: RosterWho::Owner,
            ..account(1, "alex", Role::ReadWrite)
        };
        let dana = account(2, "dana", Role::ReadOnly);
        let sam = account(3, "sam", Role::ReadWrite);
        let phone = RosterMember {
            who: RosterWho::Device,
            ..account(4, "alex", Role::ReadWrite)
        };
        let alone = [me.clone()];
        let with_dana = [me.clone(), dana.clone()];
        assert_eq!(
            roster_change(&alone, &with_dana, "build").as_deref(),
            Some("dana is now watching build")
        );
        assert_eq!(
            roster_change(&with_dana, &[me.clone(), dana.clone(), sam], "build").as_deref(),
            Some("sam can now type in build")
        );
        assert_eq!(
            roster_change(&with_dana, &alone, "build").as_deref(),
            Some("dana left build")
        );
        // The owner's own device, or nothing new: no toast.
        assert_eq!(roster_change(&alone, &[me.clone(), phone], "build"), None);
        assert_eq!(roster_change(&with_dana, &with_dana, "build"), None);
        // Names are cleaned.
        let evil = account(5, "da\u{1b}[2Jna\u{202e}", Role::ReadOnly);
        assert_eq!(
            roster_change(&alone, &[me, evil], "bu\u{7}ild").as_deref(),
            Some("da[2Jna is now watching build")
        );
    }

    #[test]
    fn the_background_opacity_is_said_in_percent() {
        assert_eq!(background(65), "Background 65 %");
        assert_eq!(background(100), "Background 100 %");
    }

    #[test]
    fn copy_counts_lines() {
        assert_eq!(copied("ls -la"), "Copied");
        assert_eq!(copied("one line\n"), "Copied");
        assert_eq!(copied(""), "Copied");
        assert_eq!(copied("a\nb"), "Copied 2 lines");
        assert_eq!(copied("a\n\nb\n"), "Copied 3 lines");
        assert_eq!(copied("a\r\nb\r\nc"), "Copied 3 lines");
    }

    #[test]
    fn boxes_overlap_only_when_they_share_area() {
        let a = [10.0, 10.0, 20.0, 10.0];
        assert!(overlap(a, [25.0, 15.0, 20.0, 10.0]));
        assert!(overlap(a, a));
        // Touching edges share nothing.
        assert!(!overlap(a, [30.0, 10.0, 5.0, 10.0]));
        assert!(!overlap(a, [10.0, 20.0, 20.0, 5.0]));
        assert!(!overlap(a, [0.0, 0.0, 5.0, 5.0]));
    }
}
