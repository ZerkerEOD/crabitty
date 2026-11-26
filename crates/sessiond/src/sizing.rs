//! Sizing policies (spec 5.4): smallest, active, largest, fixed; debounce; focus reports from following clients only (spec 5.5).
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! The policy arithmetic is `core::session_layout::session_size` (shared
//! with clients and tests); this module chooses which clients count:
//! only clients with a live connection (a slot in its resume grace never
//! counts, spec 6.10). A size change is debounced 50 ms and applied as one
//! recorded resize per pane in tree order.
//!
//! Focus reports (mode 1004, spec 5.5): a pane is focused for its program
//! when it is the session's focused pane of the active tab and at least
//! one following read-write client reports its window or outer terminal
//! focused. Independent and read-only clients never cause focus reports.

use std::time::Duration;

use crabitty_core::session_layout::{ClientArea, SessionSize, session_size};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::SizePolicy;

use crate::clients::ClientSlot;

/// Debounce of size changes (spec 5.4, our choice).
pub const DEBOUNCE: Duration = Duration::from_millis(50);

/// The session size when no client ever reported one: 80 × 24.
pub const DEFAULT_SIZE: SessionSize = SessionSize {
    cols: 80,
    rows: 24,
    cell_px: (0, 0),
};

/// The wire policy of `sessiond.size_policy`.
#[must_use]
pub fn configured_policy(p: crabitty_config::remote::SizePolicy) -> SizePolicy {
    match p {
        crabitty_config::remote::SizePolicy::Smallest => SizePolicy::Smallest,
        crabitty_config::remote::SizePolicy::Active => SizePolicy::Active,
        crabitty_config::remote::SizePolicy::Largest => SizePolicy::Largest,
    }
}

/// The areas of the clients that count for sizing: connected ones.
pub fn areas<'a>(clients: impl IntoIterator<Item = &'a ClientSlot>) -> Vec<ClientArea> {
    clients
        .into_iter()
        .filter(|c| c.connected())
        .map(|c| ClientArea {
            cols: c.area.cols,
            rows: c.area.rows,
            cell_px: c.cell_px,
            read_write: c.read_write(),
            following: c.following(),
            last_active: c.last_active,
        })
        .collect()
}

/// The session size under `policy` for these clients (spec 5.4); with no
/// connected client the session keeps `last`.
pub fn compute<'a>(
    policy: SizePolicy,
    clients: impl IntoIterator<Item = &'a ClientSlot>,
    last: SessionSize,
) -> SessionSize {
    let a = areas(clients);
    if a.is_empty() {
        // Fixed sessions take their size even with nobody attached.
        if let SizePolicy::Fixed { .. } = policy {
            return session_size(
                policy,
                &[ClientArea {
                    cell_px: last.cell_px,
                    ..ClientArea::default()
                }],
                last,
            );
        }
        return last;
    }
    session_size(policy, &a, last)
}

/// Whether some following read-write client reports focus (spec 5.5).
pub fn session_focused<'a>(clients: impl IntoIterator<Item = &'a ClientSlot>) -> bool {
    clients
        .into_iter()
        .any(|c| c.connected() && c.read_write() && c.following() && c.presence.focused)
}

/// The pane that should be focused for its program: the session's
/// focused pane, when the session is focused.
#[must_use]
pub fn focus_target(focused_pane: Option<PaneId>, session_focused: bool) -> Option<PaneId> {
    focused_pane.filter(|_| session_focused)
}

/// The focus state last reported to programs, and the reports a change
/// needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FocusReports {
    current: Option<PaneId>,
}

impl FocusReports {
    /// The pane focused for its program now.
    #[must_use]
    pub fn current(&self) -> Option<PaneId> {
        self.current
    }

    /// Moves to `target`; returns the reports to send in order: `(pane,
    /// false)` for the pane losing focus, then `(pane, true)` for the one
    /// gaining it.
    pub fn update(&mut self, target: Option<PaneId>) -> Vec<(PaneId, bool)> {
        if target == self.current {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(old) = self.current {
            out.push((old, false));
        }
        if let Some(new) = target {
            out.push((new, true));
        }
        self.current = target;
        out
    }

    /// Forgets a pane that went away (no report is sent to it).
    pub fn forget(&mut self, pane: PaneId) {
        if self.current == Some(pane) {
            self.current = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clients::{INTENTS_PER_SEC, RateLimiter};
    use crabitty_session_proto::ids::{ClientId, SessionId};
    use crabitty_session_proto::msg::{Area, Presence, Role, Subscription, ViewMode};

    fn slot(id: u64, cols: u16, rows: u16, role: Role, view: ViewMode) -> ClientSlot {
        ClientSlot {
            id: ClientId(id),
            conn: Some(crate::msg::ConnId(id)),
            session: SessionId(1),
            role,
            view,
            area: Area { cols, rows },
            cell_px: (u16::try_from(id).unwrap(), 10),
            presence: Presence::default(),
            last_active: id,
            resume_token: [0; 16],
            independent: None,
            subscription: Subscription::All,
            streaming: Default::default(),
            intents: RateLimiter::new(INTENTS_PER_SEC),
            dropped_at: None,
            kind: crabitty_session_proto::msg::ClientKind::Test,
            guest: false,
        }
    }

    const RW: Role = Role::ReadWrite;
    const RO: Role = Role::ReadOnly;
    const F: ViewMode = ViewMode::Follow;
    const I: ViewMode = ViewMode::Independent;

    #[test]
    fn smallest_counts_following_read_write_clients() {
        let c = [
            slot(1, 120, 40, RW, F),
            slot(2, 100, 50, RW, F),
            slot(3, 50, 10, RO, F),
            slot(4, 40, 10, RW, I),
        ];
        let s = compute(SizePolicy::Smallest, &c, DEFAULT_SIZE);
        assert_eq!((s.cols, s.rows), (100, 40));
        // The cell size of the most recently active of the counted set.
        assert_eq!(s.cell_px, (2, 10));
        // Only read-only and independent clients: they count.
        let s = compute(SizePolicy::Smallest, &c[2..], DEFAULT_SIZE);
        assert_eq!((s.cols, s.rows), (40, 10));
    }

    #[test]
    fn largest_active_and_fixed() {
        let mut c = [slot(1, 120, 40, RW, F), slot(2, 100, 50, RW, F)];
        let s = compute(SizePolicy::Largest, &c, DEFAULT_SIZE);
        assert_eq!((s.cols, s.rows), (120, 50));
        c[0].last_active = 9;
        let s = compute(SizePolicy::Active, &c, DEFAULT_SIZE);
        assert_eq!((s.cols, s.rows), (120, 40));
        let s = compute(SizePolicy::Fixed { cols: 33, rows: 11 }, &c, DEFAULT_SIZE);
        assert_eq!((s.cols, s.rows), (33, 11));
        let s = compute(SizePolicy::Fixed { cols: 33, rows: 11 }, &[], DEFAULT_SIZE);
        assert_eq!((s.cols, s.rows), (33, 11));
    }

    #[test]
    fn dropped_clients_do_not_count_and_no_client_keeps_the_size() {
        let mut c = [slot(1, 120, 40, RW, F), slot(2, 60, 20, RW, F)];
        c[1].conn = None;
        let s = compute(SizePolicy::Smallest, &c, DEFAULT_SIZE);
        assert_eq!((s.cols, s.rows), (120, 40));
        let last = SessionSize {
            cols: 70,
            rows: 21,
            cell_px: (1, 2),
        };
        c[0].conn = None;
        assert_eq!(compute(SizePolicy::Smallest, &c, last), last);
    }

    #[test]
    fn focus_reports_come_from_following_read_write_clients_only() {
        let mut c = [slot(1, 80, 24, RW, I), slot(2, 80, 24, RO, F)];
        c[0].presence.focused = true;
        c[1].presence.focused = true;
        // An independent client and a read-only one: no focus.
        assert!(!session_focused(&c));
        c[0].view = F;
        assert!(session_focused(&c));
        c[0].presence.focused = false;
        assert!(!session_focused(&c));

        let mut f = FocusReports::default();
        let (a, b) = (PaneId(10), PaneId(11));
        assert_eq!(f.update(focus_target(Some(a), true)), [(a, true)]);
        assert_eq!(f.update(focus_target(Some(a), true)), []);
        assert_eq!(
            f.update(focus_target(Some(b), true)),
            [(a, false), (b, true)]
        );
        assert_eq!(f.update(focus_target(Some(b), false)), [(b, false)]);
        assert_eq!(f.update(None), []);
        f.update(Some(a));
        f.forget(a);
        assert_eq!(f.current(), None);
    }

    #[test]
    fn config_policies_map() {
        use crabitty_config::remote::SizePolicy as C;
        assert_eq!(configured_policy(C::Smallest), SizePolicy::Smallest);
        assert_eq!(configured_policy(C::Active), SizePolicy::Active);
        assert_eq!(configured_policy(C::Largest), SizePolicy::Largest);
    }
}
