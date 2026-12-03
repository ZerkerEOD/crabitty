//! The daemon-wide limits of spec 4.5 with their hard maxima; refusals never evict.
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! A configured value outside `1..=hard maximum` is clamped (the config
//! crate already validates the ranges; the clamp keeps a hand-built
//! [`crabitty_config::remote::SessiondLimits`] safe too). Exceeding a limit
//! refuses the new item with a [`LimitRefusal`] whose message the client
//! shows; nothing that exists is ever evicted to make room.

use crabitty_config::remote::SessiondLimits;
use crabitty_core::session_layout::LayoutRules;
use crabitty_session_proto::msg::LimitSummary;

/// Hard maxima of spec 4.5.
pub mod hard {
    /// Sessions per daemon.
    pub const SESSIONS: u32 = 1024;
    /// Panes per session (tabs and parked).
    pub const PANES_PER_SESSION: u32 = 1024;
    /// Panes per daemon.
    pub const PANES: u32 = 4096;
    /// Tabs per session.
    pub const TABS_PER_SESSION: u32 = 512;
    /// Clients per session.
    pub const CLIENTS_PER_SESSION: u32 = 64;
    /// Clients per daemon.
    pub const CLIENTS: u32 = 256;
    /// Pending (pre-handshake) connections.
    pub const PENDING_CONNECTIONS: u32 = 64;
    /// Output ring per pane.
    pub const OUTPUT_RING: u64 = 64 << 20;
    /// Smallest output ring the config accepts.
    pub const OUTPUT_RING_MIN: u64 = 64 << 10;
    /// Events per second into the bus.
    pub const EVENT_RATE: u32 = 1000;
    /// Decoded image budget of the process.
    pub const IMAGE_BUDGET: u64 = 4 << 30;
    /// Control attachments on one session.
    pub const CONTROL_PER_SESSION: u32 = 32;
    /// Control attachments per daemon.
    pub const CONTROL: u32 = 64;
    /// Connections that follow screens at once.
    pub const SCREEN_WATCHERS: u32 = 16;
    /// Panes one connection follows.
    pub const SCREEN_WATCH_PANES: u32 = 256;
}

/// History rows the daemon puts into an attach snapshot at most (the
/// `LimitSummary::snapshot_history_rows` cap; a client may ask for fewer).
pub const SNAPSHOT_HISTORY_ROWS: u32 = 10_000;

/// The limits in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaemonLimits {
    /// Sessions per daemon.
    pub sessions: u32,
    /// Panes per session (tabs and parked).
    pub panes_per_session: u32,
    /// Panes per daemon.
    pub panes: u32,
    /// Tabs per session.
    pub tabs_per_session: u32,
    /// Clients attached to one session.
    pub clients_per_session: u32,
    /// Clients connected to the daemon.
    pub clients: u32,
    /// Connections still in their handshake.
    pub pending_connections: u32,
    /// Output ring per pane in bytes.
    pub output_ring: u64,
    /// Events per second into the bus.
    pub event_rate: u32,
    /// Decoded image budget in bytes.
    pub image_budget: u64,
    /// Control attachments on one session. They are counted apart from
    /// the clients: neither takes a place of the other.
    pub control_per_session: u32,
    /// Control attachments on the daemon.
    pub control: u32,
    /// Connections that follow the screens of panes at once. Counted
    /// apart from the control attachments.
    pub screen_watchers: u32,
    /// Panes one connection follows at once.
    pub screen_watch_panes: u32,
}

impl Default for DaemonLimits {
    fn default() -> Self {
        Self::from_config(&SessiondLimits::default(), 4 << 20)
    }
}

fn clamp32(v: u32, max: u32) -> u32 {
    v.clamp(1, max)
}

impl DaemonLimits {
    /// The limits of `[sessiond.limits]` and `sessiond.output_ring`,
    /// clamped to `1..=hard maximum`.
    #[must_use]
    pub fn from_config(l: &SessiondLimits, output_ring: u64) -> Self {
        Self {
            sessions: clamp32(l.sessions, hard::SESSIONS),
            panes_per_session: clamp32(l.panes_per_session, hard::PANES_PER_SESSION),
            panes: clamp32(l.panes, hard::PANES),
            tabs_per_session: clamp32(l.tabs_per_session, hard::TABS_PER_SESSION),
            clients_per_session: clamp32(l.clients_per_session, hard::CLIENTS_PER_SESSION),
            clients: clamp32(l.clients, hard::CLIENTS),
            pending_connections: clamp32(l.pending_connections, hard::PENDING_CONNECTIONS),
            output_ring: output_ring.clamp(hard::OUTPUT_RING_MIN, hard::OUTPUT_RING),
            event_rate: clamp32(l.event_rate, hard::EVENT_RATE),
            image_budget: l.image_budget.as_bytes().clamp(1, hard::IMAGE_BUDGET),
            control_per_session: clamp32(l.control_per_session, hard::CONTROL_PER_SESSION),
            control: clamp32(l.control, hard::CONTROL),
            screen_watchers: clamp32(l.screen_watch.connections, hard::SCREEN_WATCHERS),
            screen_watch_panes: clamp32(l.screen_watch.panes, hard::SCREEN_WATCH_PANES),
        }
    }

    /// The summary sent in `ServerHello`.
    #[must_use]
    pub fn summary(&self) -> LimitSummary {
        LimitSummary {
            sessions: self.sessions,
            panes_per_session: self.panes_per_session,
            panes: self.panes,
            tabs_per_session: self.tabs_per_session,
            clients_per_session: self.clients_per_session,
            clients: self.clients,
            output_ring: self.output_ring,
            snapshot_history_rows: SNAPSHOT_HISTORY_ROWS,
        }
    }

    /// The layout rules carrying the per-session limits (the layout refuses
    /// a new tab or pane past them itself).
    #[must_use]
    pub fn layout_rules(&self, base: LayoutRules) -> LayoutRules {
        LayoutRules {
            max_tabs: self.tabs_per_session as usize,
            max_panes: self.panes_per_session as usize,
            ..base
        }
    }

    /// A new session with one pane, when `sessions` exist and the daemon
    /// holds `panes` panes.
    pub fn check_new_session(&self, sessions: usize, panes: usize) -> Result<(), LimitRefusal> {
        if sessions >= self.sessions as usize {
            return Err(LimitRefusal::Sessions(self.sessions));
        }
        if panes >= self.panes as usize {
            return Err(LimitRefusal::Panes(self.panes));
        }
        Ok(())
    }

    /// `add` new panes, when the session holds `session_panes` and the
    /// daemon `daemon_panes`.
    pub fn check_new_panes(
        &self,
        session_panes: usize,
        daemon_panes: usize,
        add: usize,
    ) -> Result<(), LimitRefusal> {
        if add == 0 {
            return Ok(());
        }
        if session_panes + add > self.panes_per_session as usize {
            return Err(LimitRefusal::PanesPerSession(self.panes_per_session));
        }
        if daemon_panes + add > self.panes as usize {
            return Err(LimitRefusal::Panes(self.panes));
        }
        Ok(())
    }

    /// A new tab in a session of `tabs` tabs.
    pub fn check_new_tab(&self, tabs: usize) -> Result<(), LimitRefusal> {
        if tabs >= self.tabs_per_session as usize {
            return Err(LimitRefusal::Tabs(self.tabs_per_session));
        }
        Ok(())
    }

    /// One more client attached to a session of `session_clients`.
    pub fn check_attach(&self, session_clients: usize) -> Result<(), LimitRefusal> {
        if session_clients >= self.clients_per_session as usize {
            return Err(LimitRefusal::ClientsPerSession(self.clients_per_session));
        }
        Ok(())
    }

    /// One more connection past its hello, when `connected` are.
    pub fn check_connection(&self, connected: usize) -> Result<(), LimitRefusal> {
        if connected >= self.clients as usize {
            return Err(LimitRefusal::Clients(self.clients));
        }
        Ok(())
    }

    /// One more control attachment, when the session has
    /// `session_controls` and the daemon `daemon_controls`.
    pub fn check_control(
        &self,
        session_controls: usize,
        daemon_controls: usize,
    ) -> Result<(), LimitRefusal> {
        if daemon_controls >= self.control as usize {
            return Err(LimitRefusal::Control(self.control));
        }
        if session_controls >= self.control_per_session as usize {
            return Err(LimitRefusal::ControlPerSession(self.control_per_session));
        }
        Ok(())
    }

    /// A connection that follows `watching` panes asks for `adding` more,
    /// when `watchers` other connections follow screens.
    pub fn check_screen_watch(
        &self,
        watchers: usize,
        watching: usize,
        adding: usize,
    ) -> Result<(), LimitRefusal> {
        if watching == 0 && adding > 0 && watchers >= self.screen_watchers as usize {
            return Err(LimitRefusal::ScreenWatchers(self.screen_watchers));
        }
        if watching.saturating_add(adding) > self.screen_watch_panes as usize {
            return Err(LimitRefusal::ScreenWatchPanes(self.screen_watch_panes));
        }
        Ok(())
    }
}

/// A limit that refused a new item (with the limit's value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitRefusal {
    /// Sessions per daemon.
    Sessions(u32),
    /// Panes per session.
    PanesPerSession(u32),
    /// Panes per daemon.
    Panes(u32),
    /// Tabs per session.
    Tabs(u32),
    /// Clients per session.
    ClientsPerSession(u32),
    /// Clients per daemon.
    Clients(u32),
    /// Control attachments per session.
    ControlPerSession(u32),
    /// Control attachments per daemon.
    Control(u32),
    /// Connections of one other account.
    GuestsPerAccount(u32),
    /// Connections of other accounts, all together.
    Guests(u32),
    /// Other accounts' clients attached to one session.
    GuestsPerSession(u32),
    /// Other accounts' control attachments on one session.
    GuestControlsPerSession(u32),
    /// Connections that follow screens.
    ScreenWatchers(u32),
    /// Panes one connection follows.
    ScreenWatchPanes(u32),
}

impl std::fmt::Display for LimitRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sessions(n) => write!(f, "this daemon already has {n} sessions (its limit)"),
            Self::PanesPerSession(n) => {
                write!(f, "this session already has {n} panes (its limit)")
            }
            Self::Panes(n) => write!(f, "this daemon already has {n} panes (its limit)"),
            Self::Tabs(n) => write!(f, "this session already has {n} tabs (its limit)"),
            Self::ClientsPerSession(n) => {
                write!(
                    f,
                    "this session already has {n} clients attached (its limit)"
                )
            }
            Self::Clients(n) => write!(f, "this daemon already has {n} clients (its limit)"),
            Self::ControlPerSession(n) => write!(
                f,
                "this session already has {n} programs working on it (its limit)"
            ),
            Self::Control(n) => write!(
                f,
                "this daemon already has {n} programs working on its sessions (its limit)"
            ),
            Self::GuestsPerAccount(n) => write!(
                f,
                "this account already has {n} connections to these sessions (its limit)"
            ),
            Self::Guests(n) => write!(
                f,
                "{n} connections from other accounts are open already (their limit)"
            ),
            Self::GuestsPerSession(n) => write!(
                f,
                "this session already has {n} clients of other accounts attached (their limit)"
            ),
            Self::GuestControlsPerSession(n) => write!(
                f,
                "this session already has {n} programs of other accounts working on it (their limit)"
            ),
            Self::ScreenWatchers(n) => write!(
                f,
                "{n} programs already follow screens, the most the background session service \
                 allows at once"
            ),
            Self::ScreenWatchPanes(n) => {
                write!(f, "a program may follow at most {n} panes at once")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::units::ByteSize;

    #[test]
    fn defaults_are_the_spec_table() {
        let l = DaemonLimits::default();
        assert_eq!(
            (l.sessions, l.panes_per_session, l.panes, l.tabs_per_session),
            (64, 256, 1024, 128)
        );
        assert_eq!(
            (l.clients_per_session, l.clients, l.pending_connections),
            (16, 64, 16)
        );
        assert_eq!(l.output_ring, 4 << 20);
        assert_eq!(l.event_rate, 100);
        assert_eq!((l.control_per_session, l.control), (8, 16));
        assert_eq!((l.screen_watchers, l.screen_watch_panes), (4, 64));
        let s = l.summary();
        assert_eq!(s.sessions, 64);
        assert_eq!(s.output_ring, 4 << 20);
    }

    #[test]
    fn configured_values_are_clamped_to_the_hard_maxima() {
        let c = SessiondLimits {
            sessions: 999_999,
            panes_per_session: 0,
            panes: 10_000,
            tabs_per_session: 9_999,
            clients_per_session: 1_000,
            clients: 1_000,
            pending_connections: 1_000,
            image_budget: ByteSize::gib(100),
            event_rate: 1_000_000,
            control_per_session: 1_000,
            control: 0,
            screen_watch: crabitty_config::remote::ScreenWatchLimits {
                connections: 1_000,
                panes: 0,
            },
        };
        let l = DaemonLimits::from_config(&c, 1 << 40);
        assert_eq!(l.sessions, hard::SESSIONS);
        assert_eq!(l.panes_per_session, 1);
        assert_eq!(l.panes, hard::PANES);
        assert_eq!(l.tabs_per_session, hard::TABS_PER_SESSION);
        assert_eq!(l.clients_per_session, hard::CLIENTS_PER_SESSION);
        assert_eq!(l.clients, hard::CLIENTS);
        assert_eq!(l.pending_connections, hard::PENDING_CONNECTIONS);
        assert_eq!(l.output_ring, hard::OUTPUT_RING);
        assert_eq!(l.event_rate, hard::EVENT_RATE);
        assert_eq!(l.image_budget, hard::IMAGE_BUDGET);
        assert_eq!(l.control_per_session, hard::CONTROL_PER_SESSION);
        assert_eq!(l.control, 1);
        assert_eq!(l.screen_watchers, hard::SCREEN_WATCHERS);
        assert_eq!(l.screen_watch_panes, 1);
        assert_eq!(
            DaemonLimits::from_config(&c, 1).output_ring,
            hard::OUTPUT_RING_MIN
        );
    }

    #[test]
    fn refusals_at_each_limit() {
        let c = SessiondLimits {
            sessions: 2,
            panes_per_session: 3,
            panes: 4,
            tabs_per_session: 2,
            clients_per_session: 1,
            clients: 2,
            control_per_session: 2,
            control: 3,
            ..SessiondLimits::default()
        };
        let l = DaemonLimits::from_config(&c, 4 << 20);
        assert_eq!(l.check_new_session(1, 3), Ok(()));
        assert_eq!(l.check_new_session(2, 0), Err(LimitRefusal::Sessions(2)));
        assert_eq!(l.check_new_session(0, 4), Err(LimitRefusal::Panes(4)));
        assert_eq!(l.check_new_panes(2, 2, 1), Ok(()));
        assert_eq!(l.check_new_panes(2, 2, 0), Ok(()));
        assert_eq!(
            l.check_new_panes(3, 3, 1),
            Err(LimitRefusal::PanesPerSession(3))
        );
        assert_eq!(l.check_new_panes(1, 4, 1), Err(LimitRefusal::Panes(4)));
        assert_eq!(l.check_new_tab(1), Ok(()));
        assert_eq!(l.check_new_tab(2), Err(LimitRefusal::Tabs(2)));
        assert_eq!(l.check_attach(0), Ok(()));
        assert_eq!(l.check_attach(1), Err(LimitRefusal::ClientsPerSession(1)));
        assert_eq!(l.check_connection(1), Ok(()));
        assert_eq!(l.check_connection(2), Err(LimitRefusal::Clients(2)));
        assert_eq!(l.check_control(1, 2), Ok(()));
        assert_eq!(
            l.check_control(2, 2),
            Err(LimitRefusal::ControlPerSession(2))
        );
        assert_eq!(l.check_control(0, 3), Err(LimitRefusal::Control(3)));
        assert!(LimitRefusal::Tabs(2).to_string().contains("2 tabs"));
        let rules = l.layout_rules(LayoutRules::default());
        assert_eq!((rules.max_tabs, rules.max_panes), (2, 3));
    }

    #[test]
    fn screen_watches_are_limited_by_connections_and_by_panes() {
        let l = DaemonLimits::from_config(
            &SessiondLimits {
                screen_watch: crabitty_config::remote::ScreenWatchLimits {
                    connections: 2,
                    panes: 3,
                },
                ..SessiondLimits::default()
            },
            4 << 20,
        );
        // A connection that follows nothing yet takes a place.
        assert_eq!(l.check_screen_watch(1, 0, 3), Ok(()));
        assert_eq!(
            l.check_screen_watch(2, 0, 1),
            Err(LimitRefusal::ScreenWatchers(2))
        );
        // One that follows already adds panes up to its limit.
        assert_eq!(l.check_screen_watch(2, 1, 2), Ok(()));
        assert_eq!(
            l.check_screen_watch(0, 2, 2),
            Err(LimitRefusal::ScreenWatchPanes(3))
        );
        assert_eq!(
            l.check_screen_watch(0, 0, 4),
            Err(LimitRefusal::ScreenWatchPanes(3))
        );
        // The control attachments are counted apart.
        assert_eq!(l.check_control(0, 0), Ok(()));
    }
}
