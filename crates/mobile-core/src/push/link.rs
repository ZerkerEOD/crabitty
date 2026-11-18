//! What registration reaches over the network (mobile spec 8.2): a
//! control connection to a paired host (`WatchPaired`, `PushTarget`) and
//! an HTTP exchange pinned to a relay or grant service. [`Live`] dials
//! through the device agent and speaks HTTPS through
//! the mobile-net crate; tests put their own [`Backend`] in place
//! (`set_backend`, `testing` only).

use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_crypto::KeyId;
use hermitty_device_agent::{AgentError, RoutePref};
use hermitty_mobile_net::{ExchangePolicy, HttpsExchange, PlatformVerifier};
use hermitty_relay_client::{Exchange, RelayUrl};
use hermitty_session_client::{
    ClientError, Connection, HelloOptions, RequestError, WatchPairedGrant,
};
use hermitty_session_proto::msg::{ClientKind, ErrorCode};

use crate::api::CoreError;
use crate::api::ctx::Ctx;

/// How long dialling a host for registration may take.
pub const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
/// The relay and grant exchanges' deadline (7.6).
pub const EXCHANGE_DEADLINE: Duration = Duration::from_secs(15);

/// Why a host request failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The host could not be reached (try again at the next connection).
    Unreachable(String),
    /// The host refused the push target because it names a relay the
    /// host is not enrolled with (Phase 6 spec 10.3).
    AnotherRelay,
    /// The host refused for another reason (fixed text only).
    Refused(String),
}

/// One control connection to a paired host.
pub trait HostLink: Send {
    /// `WatchPaired { push }` (Phase 6 spec 10.2).
    fn watch_paired(&mut self, push: bool) -> Result<WatchPairedGrant, LinkError>;
    /// `PushTarget` (Phase 6 spec 10.3).
    fn push_target(
        &mut self,
        push_id: [u8; 16],
        relay_url: &str,
        enabled: bool,
    ) -> Result<(), LinkError>;
}

/// The network seams of the push module.
pub trait Backend: Send + Sync {
    /// A control connection to `host`.
    fn link(&self, ctx: &Arc<Ctx>, host: &KeyId) -> Result<Box<dyn HostLink>, LinkError>;
    /// An exchange pinned to `origin` (a relay or the grant service).
    fn exchange(&self, ctx: &Arc<Ctx>, origin: &RelayUrl) -> Box<dyn Exchange>;
}

/// The production backend.
pub struct Live;

fn agent_error(e: &AgentError) -> LinkError {
    match e {
        AgentError::Refused(_) | AgentError::KeyChanged | AgentError::Expired => {
            LinkError::Refused("the host refused the connection".into())
        }
        other => LinkError::Unreachable(other.to_string()),
    }
}

fn request_error(e: RequestError) -> LinkError {
    match e {
        RequestError::Client(ClientError::Daemon {
            code: ErrorCode::Invalid,
            ..
        }) => LinkError::AnotherRelay,
        RequestError::Client(ClientError::Daemon { .. })
        | RequestError::Unsupported(_)
        | RequestError::Unpaired => LinkError::Refused("the host refused push".into()),
        other => LinkError::Unreachable(other.to_string()),
    }
}

struct LiveLink(Connection);

impl HostLink for LiveLink {
    fn watch_paired(&mut self, push: bool) -> Result<WatchPairedGrant, LinkError> {
        self.0.watch_paired(push).map_err(request_error)
    }

    fn push_target(
        &mut self,
        push_id: [u8; 16],
        relay_url: &str,
        enabled: bool,
    ) -> Result<(), LinkError> {
        self.0
            .push_target(push_id, relay_url, enabled)
            .map_err(request_error)
    }
}

impl Backend for Live {
    fn link(&self, ctx: &Arc<Ctx>, host: &KeyId) -> Result<Box<dyn HostLink>, LinkError> {
        let agent = ctx
            .agent()
            .map_err(|e| LinkError::Unreachable(e.to_string()))?;
        let c = agent
            .connect(
                host,
                RoutePref::Auto,
                None,
                Instant::now() + CONNECT_DEADLINE,
            )
            .map_err(|e| agent_error(&e))?;
        // A promoted rotation changed the host's id (7.3).
        ctx.key_seen(host, &c.daemon_key);
        ctx.flush_rekeys();
        let mut hello = HelloOptions::new(ClientKind::Mobile, &ctx.config.app_version);
        // 7.3: frames through the broker are capped at 64 KiB.
        if matches!(c.route, hermitty_device_agent::Route::Broker { .. }) {
            hello.max_frame = 64 << 10;
        }
        let conn = Connection::open(c.transport, hello)
            .map_err(|e| LinkError::Unreachable(e.to_string()))?;
        Ok(Box::new(LiveLink(conn)))
    }

    fn exchange(&self, ctx: &Arc<Ctx>, origin: &RelayUrl) -> Box<dyn Exchange> {
        Box::new(HttpsExchange::pinned(
            origin,
            PlatformVerifier::new(Arc::clone(&ctx.trust)),
            ExchangePolicy {
                allow_http_private: false,
                max_body: hermitty_relay_client::answers::MAX_INBOX_ANSWER,
                deadline: EXCHANGE_DEADLINE,
            },
        ))
    }
}

/// The backend in use: a test's, else [`Live`].
pub fn backend(ctx: &Arc<Ctx>) -> Arc<dyn Backend> {
    ctx.push.backend().unwrap_or_else(|| Arc::new(Live))
}

impl From<LinkError> for CoreError {
    fn from(e: LinkError) -> Self {
        match e {
            LinkError::Unreachable(m) => CoreError::Unreachable { detail: m },
            LinkError::AnotherRelay => CoreError::Refused {
                detail: super::failure_text(super::FAIL_ANOTHER_RELAY).into(),
            },
            LinkError::Refused(m) => CoreError::Refused { detail: m },
        }
    }
}
