//! What the hosts module asks of the device agent (mobile spec 11.6), as
//! one internal trait: the real implementation goes through
//! `Ctx::agent()` (and reads `daemons.json` directly, so listing hosts
//! never creates the device key); tests put a fake in its place.

use std::path::PathBuf;
use std::time::Instant;

use hermitty_crypto::KeyId;
use hermitty_device_agent::{AgentError, PairOutcome, Route, RoutePref};
use hermitty_pairing::KnownDaemons;
use hermitty_session_client::{Connection, HelloOptions};
use hermitty_session_proto::msg::ClientKind;

use crate::api::ctx::Ctx;
use crate::api::{CoreError, RoutePref as ApiRoutePref};

/// The frame cap over direct TLS (7.1).
const MAX_FRAME_DIRECT: u32 = 256 << 10;
/// The frame cap through the broker (7.3).
const MAX_FRAME_HOSTED: u32 = 64 << 10;

/// The device-agent operations the hosts module uses.
pub trait AgentOps: Send + Sync {
    /// The known daemons (`<state>/device/daemons.json`).
    fn known(&self, ctx: &Ctx) -> Result<KnownDaemons, AgentError>;
    /// Pairs from a URI (`DeviceAgent::pair_uri`).
    fn pair_uri(
        &self,
        ctx: &Ctx,
        uri: &str,
        join: bool,
        deadline: Instant,
    ) -> Result<PairOutcome, AgentError>;
    /// Short-code step 1 (`DeviceAgent::pair_check`): sends nothing.
    fn pair_check(
        &self,
        ctx: &Ctx,
        endpoint: &str,
        code: &str,
        deadline: Instant,
    ) -> Result<[u8; 16], AgentError>;
    /// Short-code step 2 (`DeviceAgent::pair_short`).
    fn pair_short(
        &self,
        ctx: &Ctx,
        endpoint: &str,
        code: &str,
        expect: [u8; 16],
        deadline: Instant,
    ) -> Result<PairOutcome, AgentError>;
    /// Connects and sends `DeviceLeave` (18.2).
    fn leave(
        &self,
        ctx: &Ctx,
        daemon: &KeyId,
        pref: RoutePref,
        deadline: Instant,
    ) -> Result<(), AgentError>;
    /// Connects and renews the ticket when it expires within `within_ms`
    /// of `now_ms` (`DeviceAgent::renew_ticket_within`); `Ok(true)` when
    /// renewed.
    fn renew(
        &self,
        ctx: &Ctx,
        daemon: &KeyId,
        pref: RoutePref,
        deadline: Instant,
        now_ms: u64,
        within_ms: u64,
    ) -> Result<bool, AgentError>;
    /// The stored ticket's expiry.
    fn ticket_expiry(&self, ctx: &Ctx, daemon: &KeyId) -> Option<u64>;
    /// Forgets the daemon's entry, `K_notify` entries and ticket.
    fn forget(&self, ctx: &Ctx, daemon: &KeyId) -> Result<(), AgentError>;
}

/// The path of `daemons.json` (6.3).
#[must_use]
pub fn daemons_path(ctx: &Ctx) -> PathBuf {
    PathBuf::from(&ctx.config.state_dir)
        .join("device")
        .join("daemons.json")
}

/// The real agent.
#[derive(Debug, Default)]
pub struct RealAgent;

fn agent_of(ctx: &Ctx) -> Result<std::sync::Arc<hermitty_device_agent::DeviceAgent>, AgentError> {
    ctx.agent().map_err(|e| AgentError::Platform(e.to_string()))
}

/// A connection over a dialled transport (7.1: client kind `Mobile`,
/// every feature this build offers, the route's frame cap).
fn open(ctx: &Ctx, c: hermitty_device_agent::Connected) -> Result<Connection, AgentError> {
    let mut h = HelloOptions::new(ClientKind::Mobile, &ctx.config.app_version);
    h.max_frame = match c.route {
        Route::Direct(_) => MAX_FRAME_DIRECT,
        Route::Broker { .. } => MAX_FRAME_HOSTED,
    };
    Connection::open(c.transport, h)
        .map_err(|_| AgentError::Unreachable("the host did not answer".to_owned()))
}

impl AgentOps for RealAgent {
    fn known(&self, ctx: &Ctx) -> Result<KnownDaemons, AgentError> {
        KnownDaemons::load(&daemons_path(ctx)).map_err(|e| AgentError::Storage(e.to_string()))
    }

    fn pair_uri(
        &self,
        ctx: &Ctx,
        uri: &str,
        join: bool,
        deadline: Instant,
    ) -> Result<PairOutcome, AgentError> {
        agent_of(ctx)?.pair_uri(uri, join, deadline)
    }

    fn pair_check(
        &self,
        ctx: &Ctx,
        endpoint: &str,
        code: &str,
        deadline: Instant,
    ) -> Result<[u8; 16], AgentError> {
        agent_of(ctx)?.pair_check(endpoint, code, deadline)
    }

    fn pair_short(
        &self,
        ctx: &Ctx,
        endpoint: &str,
        code: &str,
        expect: [u8; 16],
        deadline: Instant,
    ) -> Result<PairOutcome, AgentError> {
        agent_of(ctx)?.pair_short(endpoint, code, expect, deadline)
    }

    fn leave(
        &self,
        ctx: &Ctx,
        daemon: &KeyId,
        pref: RoutePref,
        deadline: Instant,
    ) -> Result<(), AgentError> {
        let a = agent_of(ctx)?;
        let c = a.connect(daemon, pref, None, deadline)?;
        ctx.key_seen(daemon, &c.daemon_key);
        let mut conn = open(ctx, c)?;
        conn.device_leave()
            .map_err(|_| AgentError::Refused("the host did not take the leave".to_owned()))
    }

    fn renew(
        &self,
        ctx: &Ctx,
        daemon: &KeyId,
        pref: RoutePref,
        deadline: Instant,
        now_ms: u64,
        within_ms: u64,
    ) -> Result<bool, AgentError> {
        let a = agent_of(ctx)?;
        let c = a.connect(daemon, pref, None, deadline)?;
        ctx.key_seen(daemon, &c.daemon_key);
        let current = c.daemon_key.key_id();
        let mut conn = open(ctx, c)?;
        a.renew_ticket_within(&current, &mut conn, now_ms, within_ms)
    }

    fn ticket_expiry(&self, ctx: &Ctx, daemon: &KeyId) -> Option<u64> {
        agent_of(ctx).ok()?.ticket_expiry(daemon)
    }

    fn forget(&self, ctx: &Ctx, daemon: &KeyId) -> Result<(), AgentError> {
        agent_of(ctx)?.forget(daemon)
    }
}

/// The device agent's route preference.
#[must_use]
pub fn route_pref(p: ApiRoutePref) -> RoutePref {
    match p {
        ApiRoutePref::Auto => RoutePref::Auto,
        ApiRoutePref::DirectOnly => RoutePref::DirectOnly,
        ApiRoutePref::HostedOnly => RoutePref::HostedOnly,
    }
}

/// What a user sees for an agent error while pairing (5.3 item 4): the
/// core's own sentences, never a daemon's or a service's text.
#[must_use]
pub fn pairing_error(e: AgentError) -> CoreError {
    match e {
        AgentError::Invalid(_) => CoreError::Invalid {
            detail: "this is not a valid pairing code".to_owned(),
        },
        AgentError::Unreachable(_) => CoreError::Unreachable {
            detail: "the host is unreachable".to_owned(),
        },
        AgentError::KeyChanged => CoreError::Refused {
            detail: "the host did not show the expected key: nothing was sent".to_owned(),
        },
        AgentError::Expired => CoreError::Expired {
            detail: "the invitation has expired".to_owned(),
        },
        AgentError::Refused(_) => CoreError::Refused {
            detail: "the host refused the pairing".to_owned(),
        },
        AgentError::Exists => CoreError::Exists {
            detail: "this host is already paired with another key: forget it first".to_owned(),
        },
        AgentError::Limited => CoreError::Limited {
            detail: "the host takes no more pairings now".to_owned(),
        },
        other => common_error(other, None),
    }
}

/// What a user sees for an agent error on a paired host.
#[must_use]
pub fn host_error(e: AgentError, host: &str) -> CoreError {
    common_error(e, Some(host))
}

fn common_error(e: AgentError, host: Option<&str>) -> CoreError {
    match e {
        AgentError::Invalid(_) => CoreError::Invalid {
            detail: "the request was not valid".to_owned(),
        },
        AgentError::Unreachable(_) => CoreError::Unreachable {
            detail: "the host is unreachable".to_owned(),
        },
        AgentError::KeyChanged => CoreError::KeyChanged {
            host: host.unwrap_or_default().to_owned(),
        },
        AgentError::Expired => CoreError::Expired {
            detail: "the hosted route expired: connect once over a direct route, or pair again"
                .to_owned(),
        },
        AgentError::Refused(_) => CoreError::Refused {
            detail: "the host refused".to_owned(),
        },
        AgentError::Exists => CoreError::Exists {
            detail: "this host is already paired with another key: forget it first".to_owned(),
        },
        AgentError::Limited => CoreError::Limited {
            detail: "the host takes no more requests now".to_owned(),
        },
        AgentError::Storage(m) => CoreError::Storage { detail: m },
        AgentError::Platform(m) => CoreError::Platform { detail: m },
    }
}
