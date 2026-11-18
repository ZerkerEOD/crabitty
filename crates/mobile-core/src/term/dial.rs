//! The phone's dialler (mobile spec 7.1, 7.3, 7.5): [`MobileDialer`]
//! implements `session_client::Dialer` over a [`Connector`] (the device
//! agent in the product, a test daemon's socket in host tests), keeps the
//! route that worked last, the current transport's shutdown handle (so a
//! network change can drop it at once) and the current connection's notice
//! handler (its exporter), and holds reconnects while there is no network.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use hermitty_crypto::KeyId;
use hermitty_device_agent::{AgentError, NoticeAction, Route};
use hermitty_session_client::{Connection, Dialer};
use hermitty_session_transport::{ShutdownHandle, Transport, TransportError};

use crate::api::ctx::{Ctx, Signal};
use crate::api::{CoreError, DeviceRole, RouteKind, RoutePref};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The budget of one connect through the device agent (direct endpoints at
/// 4 s each, then the broker; 7.1, 7.3).
pub(crate) const CONNECT_BUDGET: Duration = Duration::from_secs(20);

/// How long a reconnect waits for a network to return before it fails
/// (the link then retries with its backoff; 7.5).
pub(crate) const PAUSE_WAIT: Duration = Duration::from_secs(60);

/// What the user sees when a host no longer knows this device (its key
/// was revoked or expired there; the shell offers pairing again or
/// removing the host on `HostAlert::Revoked`).
pub(crate) const REVOKED: &str =
    "this device is no longer paired with this host: pair again or remove it";

/// The error for a host that refused this device as not paired.
pub(crate) fn revoked_error() -> CoreError {
    CoreError::Refused {
        detail: REVOKED.to_owned(),
    }
}

/// What the core knows of a paired host for connecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostInfo {
    /// The role this device was paired with (5.5): the most it asks for.
    /// What holds on a connection is the lower of this and what that
    /// connection's hello says (`crate::conn::hello_role`; 7.3).
    pub role: DeviceRole,
    /// The user's route preference (7.3).
    pub pref: RoutePref,
    /// The host has a hosted route (frames are capped at 64 KiB, 7.3).
    pub hosted: bool,
}

pub(crate) use crate::conn::NoticeFn;
use crate::conn::{HostSink, NoticeReport};

/// A connected transport and what goes with it.
pub(crate) struct Dialed {
    /// The transport, ready for the hello.
    pub transport: Box<dyn Transport>,
    /// The route that worked (tried first next time); `None` for a route
    /// the device agent did not choose (tests).
    pub route: Option<Route>,
    /// Direct or hosted (the top bar, 5.5).
    pub kind: RouteKind,
    /// The notice handler of this connection.
    pub notice: Option<Arc<NoticeFn>>,
}

/// How the term module reaches hosts. The product's is [`AgentConnector`];
/// host tests connect to a test daemon's socket.
pub(crate) trait Connector: Send + Sync {
    /// The host's role and route preference; `NotPaired` or `KeyChanged`
    /// refuse before any network use (5.4).
    fn host_info(&self, host: &str) -> Result<HostInfo, CoreError>;
    /// One connect.
    fn connect(
        &self,
        host: &str,
        pref: RoutePref,
        prefer: Option<&Route>,
        deadline: Instant,
    ) -> Result<Dialed, CoreError>;
    /// A connection to `host` succeeded (the hosts module renews tickets,
    /// records the time; `Signal::HostConnected`).
    fn connected(&self, host: &str) {
        let _ = host;
    }
    /// A notice moved `host` to a new `K_notify` epoch.
    fn epoch(&self, host: &str, epoch: u32) {
        let _ = (host, epoch);
    }
    /// A connection found a key other than the pin, or a notice was an
    /// invalid rotation (6.5: the hosts module marks the host).
    fn key_changed(&self, host: &str) {
        let _ = host;
    }
    /// `host` refused this device as not paired (a reconnect's hello
    /// refused `Forbidden`, or `Forbidden` to `ListSessions`): the hosts
    /// module marks it and raises `HostAlert::Revoked`.
    fn revoked(&self, host: &str) {
        let _ = host;
    }
    /// Renews `host`'s broker ticket over `conn` when due (7.4: after each
    /// connection; failures are only logged, the next connection tries
    /// again). `true` when the host refused the renewal as from a device
    /// it does not know (`Forbidden`: not paired, or revoked; the caller
    /// reports [`Connector::revoked`]).
    fn renew_ticket(&self, host: &str, conn: &mut Connection) -> bool {
        let _ = (host, conn);
        false
    }
    /// A connection to `host`, proven paired by a request it answered,
    /// gave this device `role` (`crate::conn::hello_role`): the hosts
    /// module records it when it changed (7.3: a host may lower or raise
    /// a role after the pairing).
    fn role_reported(&self, host: &str, role: DeviceRole) {
        let _ = (host, role);
    }
}

/// A host id (32 lowercase hex digits) as a key id.
pub(crate) fn key_id(host: &str) -> Result<KeyId, CoreError> {
    let b = host.as_bytes();
    if b.len() != 32 {
        return Err(CoreError::Invalid {
            detail: "a host id is 32 hex digits".into(),
        });
    }
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        let d = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        match (d(b[2 * i]), d(b[2 * i + 1])) {
            (Some(h), Some(l)) => *o = h << 4 | l,
            _ => {
                return Err(CoreError::Invalid {
                    detail: "a host id is 32 lowercase hex digits".into(),
                });
            }
        }
    }
    Ok(KeyId(out))
}

/// The device agent's errors as the interface's (texts are the agent's own,
/// never a daemon's).
pub(crate) fn agent_error(host: &str, e: AgentError) -> CoreError {
    match e {
        AgentError::Invalid(m) => CoreError::Invalid { detail: m },
        AgentError::Unreachable(m) => CoreError::Unreachable { detail: m },
        AgentError::KeyChanged => CoreError::KeyChanged { host: host.into() },
        AgentError::Expired => CoreError::Expired {
            detail: "the hosted route expired: connect once over a direct route, or pair again"
                .into(),
        },
        AgentError::Refused(m) => CoreError::Refused { detail: m },
        AgentError::Exists => CoreError::Exists {
            detail: e.to_string(),
        },
        AgentError::Limited => CoreError::Limited {
            detail: e.to_string(),
        },
        AgentError::Storage(m) => CoreError::Storage { detail: m },
        AgentError::Platform(m) => CoreError::Platform { detail: m },
    }
}

/// The product's connector: the hosts module's summary for role and route
/// preference, the device agent for the connect (7.5).
pub(crate) struct AgentConnector {
    pub ctx: Weak<Ctx>,
}

impl AgentConnector {
    fn ctx(&self) -> Result<Arc<Ctx>, CoreError> {
        self.ctx
            .upgrade()
            .ok_or_else(|| CoreError::internal("the core is shutting down"))
    }
}

impl Connector for AgentConnector {
    fn host_info(&self, host: &str) -> Result<HostInfo, CoreError> {
        let ctx = self.ctx()?;
        let host = &ctx.term.current_id(host);
        // The hosts module's own read (the same summary the shell sees):
        // role, route preference and the key-changed mark of 6.5.
        let h = crate::hosts::host(&ctx, host.to_owned()).ok_or_else(|| CoreError::NotPaired {
            host: host.to_owned(),
        })?;
        if h.key_changed {
            return Err(CoreError::KeyChanged {
                host: host.to_owned(),
            });
        }
        // Marked as revoked: no network use; the alert again, so the shell
        // can offer pairing again or removing the host.
        if crate::hosts::is_revoked(&ctx, host) {
            ctx.events
                .on_host_alert(host.to_owned(), crate::api::HostAlert::Revoked);
            return Err(revoked_error());
        }
        Ok(HostInfo {
            // The pairing's role, not the summary's (which is lowered to
            // what the host last said): a role raised again is picked up
            // by the next connection's hello.
            role: crate::hosts::paired_role(&ctx, host).unwrap_or(h.role),
            pref: h.route_pref,
            hosted: h.hosted,
        })
    }

    fn connect(
        &self,
        host: &str,
        pref: RoutePref,
        prefer: Option<&Route>,
        deadline: Instant,
    ) -> Result<Dialed, CoreError> {
        let ctx = self.ctx()?;
        let host = &ctx.term.current_id(host);
        let key = key_id(host)?;
        let pref = match pref {
            RoutePref::Auto => hermitty_device_agent::RoutePref::Auto,
            RoutePref::DirectOnly => hermitty_device_agent::RoutePref::DirectOnly,
            RoutePref::HostedOnly => hermitty_device_agent::RoutePref::HostedOnly,
        };
        let c = match ctx.agent()?.connect(&key, pref, prefer, deadline) {
            Ok(c) => c,
            Err(AgentError::KeyChanged) => {
                ctx.broadcast(&Signal::KeyChanged {
                    host: host.to_owned(),
                });
                return Err(agent_error(host, AgentError::KeyChanged));
            }
            Err(e) => return Err(agent_error(host, e)),
        };
        // A promoted rotation changed the host's id (7.3): every module
        // re-keys before this connection's `HostConnected`.
        ctx.key_seen(&key, &c.daemon_key);
        ctx.flush_rekeys();
        let key = c.daemon_key.key_id();
        let kind = match c.route {
            Route::Direct(_) => RouteKind::Direct,
            Route::Broker { .. } => RouteKind::Hosted,
        };
        let exporter = c.exporter;
        let weak = self.ctx.clone();
        let notice: Arc<NoticeFn> = Arc::new(move |n| {
            weak.upgrade()
                .and_then(|ctx| ctx.agent().ok().map(|a| a.on_notice(&key, &exporter, n)))
                .unwrap_or(NoticeAction::Forward)
        });
        Ok(Dialed {
            transport: c.transport,
            route: Some(c.route),
            kind,
            notice: Some(notice),
        })
    }

    fn connected(&self, host: &str) {
        if let Ok(ctx) = self.ctx() {
            ctx.broadcast(&Signal::HostConnected {
                host: ctx.term.current_id(host),
            });
        }
    }

    fn epoch(&self, host: &str, epoch: u32) {
        if let Ok(ctx) = self.ctx() {
            ctx.broadcast(&Signal::NotifyEpoch {
                host: ctx.term.current_id(host),
                epoch,
            });
        }
    }

    fn key_changed(&self, host: &str) {
        if let Ok(ctx) = self.ctx() {
            ctx.broadcast(&Signal::KeyChanged {
                host: ctx.term.current_id(host),
            });
        }
    }

    fn revoked(&self, host: &str) {
        if let Ok(ctx) = self.ctx() {
            ctx.broadcast(&Signal::HostRevoked {
                host: ctx.term.current_id(host),
            });
        }
    }

    fn renew_ticket(&self, host: &str, conn: &mut Connection) -> bool {
        let Ok(ctx) = self.ctx() else { return false };
        let Ok(key) = key_id(&ctx.term.current_id(host)) else {
            return false;
        };
        let Ok(agent) = ctx.agent() else {
            return false;
        };
        match agent.renew_ticket_if_due(&key, conn, ctx.clock.now_ms()) {
            Ok(_) => false,
            Err(AgentError::Refused(m)) if m == hermitty_device_agent::NOT_PAIRED => true,
            Err(_) => {
                ctx.events.on_log(
                    crate::api::LogLevel::Info,
                    "the hosted route's ticket was not renewed: the next connection tries again"
                        .to_owned(),
                );
                false
            }
        }
    }

    fn role_reported(&self, host: &str, role: DeviceRole) {
        if let Ok(ctx) = self.ctx() {
            crate::hosts::role_reported(&ctx, &ctx.term.current_id(host), role);
        }
    }
}

// ------------------------------------------------------------ dial state

#[derive(Default)]
struct DialInner {
    /// No network (`NetworkKind::None`): reconnects wait (7.5).
    paused: bool,
    /// The attachment is going away: a waiting reconnect gives up.
    cancelled: bool,
    /// The current transport's shutdown.
    shutdown: Option<ShutdownHandle>,
    /// The route that worked last.
    route: Option<Route>,
    /// Its kind.
    kind: Option<RouteKind>,
    /// The current connection's notice handler.
    notice: Option<Arc<NoticeFn>>,
    /// Successful dials (tests).
    dials: u32,
    /// The last connect's error (the first attach reports it as is).
    last_error: Option<CoreError>,
}

/// One attachment's dialling state, shared by its dialler, its notice sink
/// and the lifecycle (7.5).
#[derive(Default)]
pub(crate) struct DialState {
    inner: Mutex<DialInner>,
    changed: Condvar,
}

impl DialState {
    /// Pauses or resumes reconnects (a network change to or from `None`).
    pub(crate) fn set_paused(&self, paused: bool) {
        lock(&self.inner).paused = paused;
        self.changed.notify_all();
    }

    /// Whether reconnects wait for a network.
    pub(crate) fn paused(&self) -> bool {
        lock(&self.inner).paused
    }

    /// A waiting reconnect gives up (detach, shutdown); `false` undoes it
    /// before a re-attach.
    pub(crate) fn set_cancelled(&self, c: bool) {
        lock(&self.inner).cancelled = c;
        self.changed.notify_all();
    }

    /// Drops the current transport, so the link reconnects at once (7.5:
    /// the old socket is bound to the previous interface).
    pub(crate) fn kick(&self) {
        let h = lock(&self.inner).shutdown.clone();
        if let Some(h) = h {
            h.shutdown();
        }
    }

    /// The kind of the route in use.
    pub(crate) fn kind(&self) -> RouteKind {
        lock(&self.inner).kind.unwrap_or(RouteKind::Direct)
    }

    /// Successful dials so far.
    #[cfg(test)]
    pub(crate) fn dials(&self) -> u32 {
        lock(&self.inner).dials
    }

    /// The last connect error, taken.
    pub(crate) fn take_error(&self) -> Option<CoreError> {
        lock(&self.inner).last_error.take()
    }

    /// Sets the current connection's notice handler (tests).
    #[cfg(test)]
    pub(crate) fn set_notice_for_tests(&self, f: Arc<NoticeFn>) {
        lock(&self.inner).notice = Some(f);
    }

    fn notice(&self) -> Option<Arc<NoticeFn>> {
        lock(&self.inner).notice.clone()
    }

    /// Waits while paused (at most `max`); `Err` when cancelled or still
    /// paused.
    fn wait_network(&self, max: Duration) -> Result<(), &'static str> {
        let deadline = Instant::now() + max;
        let mut g = lock(&self.inner);
        loop {
            if g.cancelled {
                return Err("the attachment was detached");
            }
            if !g.paused {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("no network");
            }
            g = self
                .changed
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// `session_client::Dialer` over a [`Connector`] (7.5): every reconnect
/// of the link goes through the device agent with the host's route
/// preference, the route that worked last first.
pub(crate) struct MobileDialer {
    pub host: String,
    pub pref: RoutePref,
    pub connector: Arc<dyn Connector>,
    pub state: Arc<DialState>,
}

fn io(m: impl Into<String>) -> TransportError {
    TransportError::Io(std::io::Error::other(m.into()))
}

impl Dialer for MobileDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        self.state.wait_network(PAUSE_WAIT).map_err(io)?;
        let prefer = lock(&self.state.inner).route.clone();
        match self.connector.connect(
            &self.host,
            self.pref,
            prefer.as_ref(),
            Instant::now() + CONNECT_BUDGET,
        ) {
            Ok(d) => {
                let mut g = lock(&self.state.inner);
                g.shutdown = Some(d.transport.shutdown_handle());
                if d.route.is_some() {
                    g.route = d.route;
                }
                g.kind = Some(d.kind);
                g.notice = d.notice;
                g.dials += 1;
                g.last_error = None;
                drop(g);
                Ok(d.transport)
            }
            Err(e) => {
                let text = e.to_string();
                lock(&self.state.inner).last_error = Some(e);
                Err(io(text))
            }
        }
    }
}

/// The terminal link's notice sink (18.4, 7.3; the one sink type of every
/// phone connection, `crate::conn`): a rotation or an epoch goes to
/// `DeviceAgent::on_notice` with the current connection's exporter (it
/// changes with each reconnect); an invalid one closes the link for good
/// and leaves its reason in `closed`.
pub(crate) fn sink(
    host: String,
    state: Arc<DialState>,
    connector: Arc<dyn Connector>,
    closed: Arc<Mutex<Option<String>>>,
) -> Arc<HostSink> {
    HostSink::new(
        host,
        Box::new(move || state.notice()),
        report(connector),
        Some(closed),
    )
}

/// A [`Connector`]'s hooks as a sink's report.
pub(crate) fn report(connector: Arc<dyn Connector>) -> Arc<dyn NoticeReport> {
    Arc::new(Report(connector))
}

/// A [`Connector`]'s hooks as a sink's report.
struct Report(Arc<dyn Connector>);

impl NoticeReport for Report {
    fn epoch(&self, host: &str, epoch: u32) {
        self.0.epoch(host, epoch);
    }

    fn key_changed(&self, host: &str) {
        self.0.key_changed(host);
    }
}
