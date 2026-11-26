//! Client slots: roles, views, resume tokens and the resume grace (spec 5.5, 6.10, 7.3).
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! The actor's side of the seam with the connection threads
//! ([`ConnPort`], [`StreamCmd`], [`ConnInfo`]) lives in [`crate::msg`];
//! the hello is negotiated by the connection reader
//! ([`crate::conn::negotiate`]).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crabitty_session_proto::ids::{ClientId, PaneId, ResumeToken, SessionId, TabId};
use crabitty_session_proto::msg::{Area, LimitSummary, Presence, Role, Subscription, ViewMode};

pub use crate::msg::{ConnInfo, ConnPort, StreamCmd};

/// How long a dropped client's slot is kept for a resume (spec 6.10).
pub const RESUME_GRACE: Duration = Duration::from_secs(120);

/// Whether two resume tokens are equal, in time independent of where they
/// differ (the token is the only proof a resume needs, spec 6.10).
#[must_use]
pub fn token_eq(a: &ResumeToken, b: &ResumeToken) -> bool {
    let d = a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y));
    std::hint::black_box(d) == 0
}

/// Intents per second per client (spec 5.6, 6.13).
pub const INTENTS_PER_SEC: u32 = 50;

/// What the daemon says about itself in `ServerHello`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonInfo {
    /// Random per daemon life (spec 3.4).
    pub epoch: u64,
    /// The daemon's application version.
    pub app_version: String,
    /// Host label (at most 255 B).
    pub host_label: String,
    /// The identity key's id, when it has one (spec 18.4).
    pub key_id: Option<[u8; 16]>,
    /// The configured limits.
    pub limits: LimitSummary,
}

/// A fixed-window rate limiter (per second).
#[derive(Clone, Copy, Debug)]
pub struct RateLimiter {
    start: Option<Instant>,
    count: u32,
    max: u32,
}

impl RateLimiter {
    /// At most `max` per second.
    #[must_use]
    pub fn new(max: u32) -> Self {
        Self {
            start: None,
            count: 0,
            max,
        }
    }

    /// Whether one more is allowed at `now` (and counts it if so).
    pub fn allow(&mut self, now: Instant) -> bool {
        match self.start {
            Some(s) if now.duration_since(s) < Duration::from_secs(1) => {}
            _ => {
                self.start = Some(now);
                self.count = 0;
            }
        }
        if self.count >= self.max {
            return false;
        }
        self.count += 1;
        true
    }
}

/// One attached client (spec 5.5, 6.10, 7.3).
#[derive(Debug)]
pub struct ClientSlot {
    /// Id (daemon-assigned; kept across a resume).
    pub id: ClientId,
    /// The connection, `None` while within the resume grace.
    pub conn: Option<crate::msg::ConnId>,
    /// Session.
    pub session: SessionId,
    /// Role (the peer's ceiling applied).
    pub role: Role,
    /// Follow or independent (read-only clients navigate independently,
    /// but start by following, spec 5.5).
    pub view: ViewMode,
    /// Available area in cells.
    pub area: Area,
    /// Cell size in pixels.
    pub cell_px: (u16, u16),
    /// Presence (spec 12.4).
    pub presence: Presence,
    /// Ordering of the last input or focus gain (larger is more recent).
    pub last_active: u64,
    /// Names the slot across reconnects.
    pub resume_token: ResumeToken,
    /// An independent client's own tab and focus.
    pub independent: Option<(TabId, PaneId)>,
    /// What is streamed.
    pub subscription: Subscription,
    /// Panes being streamed now.
    pub streaming: BTreeSet<PaneId>,
    /// Intent rate.
    pub intents: RateLimiter,
    /// When the transport dropped (resume grace).
    pub dropped_at: Option<Instant>,
    /// The client's kind (from its hello; events name it).
    pub kind: crabitty_session_proto::msg::ClientKind,
    /// The client came in over the shared socket (another account). Kept
    /// on the slot so that it is known while the slot has no connection.
    pub guest: bool,
}

impl ClientSlot {
    /// A read-write client.
    #[must_use]
    pub fn read_write(&self) -> bool {
        self.role == Role::ReadWrite
    }

    /// Follows the session's view.
    #[must_use]
    pub fn following(&self) -> bool {
        self.view == ViewMode::Follow
    }

    /// Has a live connection (counts for sizing, spec 6.10).
    #[must_use]
    pub fn connected(&self) -> bool {
        self.conn.is_some()
    }
}

/// The role an attachment gets: what it asked for, lowered to the peer's
/// ceiling (spec 7.3).
#[must_use]
pub fn effective_role(asked: Role, ceiling: Role) -> Role {
    if asked == Role::ReadOnly || ceiling == Role::ReadOnly {
        Role::ReadOnly
    } else {
        Role::ReadWrite
    }
}

/// A sane area (1 to 4096 in each direction; 0 becomes 1).
#[must_use]
pub fn clamp_area(a: Area) -> Area {
    Area {
        cols: a.cols.clamp(1, 4096),
        rows: a.rows.clamp(1, 4096),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_allows_fifty_a_second() {
        let t0 = Instant::now();
        let mut r = RateLimiter::new(INTENTS_PER_SEC);
        for _ in 0..50 {
            assert!(r.allow(t0));
        }
        assert!(!r.allow(t0 + Duration::from_millis(999)));
        assert!(r.allow(t0 + Duration::from_millis(1000)));
    }

    #[test]
    fn roles_respect_the_ceiling() {
        assert_eq!(
            effective_role(Role::ReadWrite, Role::ReadWrite),
            Role::ReadWrite
        );
        assert_eq!(
            effective_role(Role::ReadWrite, Role::ReadOnly),
            Role::ReadOnly
        );
        assert_eq!(
            effective_role(Role::ReadOnly, Role::ReadWrite),
            Role::ReadOnly
        );
        assert_eq!(
            clamp_area(Area {
                cols: 0,
                rows: 9999
            }),
            Area {
                cols: 1,
                rows: 4096
            }
        );
    }
}
