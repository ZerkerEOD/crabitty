//! The device side of the Phase 6 protocols without a local daemon
//! (`docs/specs/mobile.md` 4.1, 7, 11.6; ADR 0134).
//!
//! On the desktop this logic lives in the local daemon (`sessiond::dial`);
//! a phone has no local daemon, so the phone core uses this crate: dialling
//! a paired daemon directly over TLS or through the broker with the pinned
//! key (7.1, 7.3), pairing in both forms (5.3), the known-daemons file,
//! the `DaemonRotation` and `NotifyEpoch` notices, `K_notify` storage, and
//! broker tickets with their automatic renewal (7.4).
//!
//! The public signatures here are fixed by W0 (integration-owned, spec
//! 23.1); DEVAGENT filled the bodies in private modules: `connect` (routes,
//! preference, pins), `dial` (one TCP or broker connection and the TLS
//! handshake), `endpoint` (host names, 7.2), `known` (`daemons.json`),
//! `pair` (both forms and `JoinFetch`), `notice` (rotation, epochs),
//! `ticket` (renewal) and `store` (key-store names). They port the desktop
//! dialler's logic (`sessiond::dial`) and link no sessiond.
//!
//! # Secrets
//! The device key stays behind the signer; pairing secrets, proofs,
//! tickets and `K_notify` live in the key store and never reach an error
//! text, a log or a `Debug` output. Error texts are this crate's own.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crabitty_broker_client::{AddressPolicy, BrokerUrl};
use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{KeyId, KeySigner, KeyStore, PublicKey};
use crabitty_pairing::{KnownDaemon, KnownDaemons, Platform, Role, Secret};
use crabitty_session_client::{Connection, DaemonNotice, SecretBytes};
use crabitty_session_tls::ExporterHandle;

mod connect;
mod dial;
mod endpoint;
mod known;
mod notice;
mod pair;
mod store;
mod ticket;

/// The renewal decision and bounds of 7.4, shared with the desktop dialler
/// (18.6; one definition, `crabitty_broker_client::renewal_due_within`): renew when no usable
/// ticket is stored or less than [`RENEW_BELOW_MS`] are left; a renewed
/// ticket may run at most [`TICKET_MAX_AHEAD_MS`] ahead.
pub use ticket::{NOT_PAIRED, RENEW_BELOW_MS, TICKET_MAX_AHEAD_MS, renewal_due};

#[cfg(test)]
mod testutil;

/// The text of the W0 stubs' errors (kept for interface stability; no
/// operation answers it any more).
pub const NOT_IMPLEMENTED: &str = "not implemented";

/// The device agent's configuration (11.6).
#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// The state directory (`<state>`; the agent uses `<state>/device/`,
    /// mobile spec 6.3).
    pub state_dir: PathBuf,
    /// This device's platform (sent when pairing).
    pub platform: Platform,
    /// This device's name (at most 64 bytes, sanitised; 5.3 item 5).
    pub device_name: String,
    /// The broker's address policy and outer trust (7.3, 7.6; the phone
    /// passes `TrustRoots::Verifier` with the platform verifier).
    pub broker_policy: AddressPolicy,
    /// The budget of each direct endpoint's connect step (4 s, 7.1).
    pub connect_step: Duration,
}

/// A route to a daemon (7.1, 7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// A direct endpoint (resolved under the policy of 7.2).
    Direct(SocketAddr),
    /// The hosted channel.
    Broker {
        /// The broker URL (without credential).
        url: BrokerUrl,
        /// The daemon's routing id.
        routing_id: [u8; 16],
    },
}

/// Which routes a connect may use (7.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoutePref {
    /// Direct endpoints first (2 s budget for the first TCP connect), then
    /// the broker; the route that worked last first.
    #[default]
    Auto,
    /// Direct endpoints only.
    DirectOnly,
    /// The broker only.
    HostedOnly,
}

/// A connected, authenticated transport to a paired daemon (7.1, 7.3).
pub struct Connected {
    /// The inner TLS transport, ready for `Connection::open`.
    pub transport: Box<dyn crabitty_session_transport::Transport>,
    /// The route that worked.
    pub route: Route,
    /// The connection's exporter (`K_notify` derivation, 7.3).
    pub exporter: ExporterHandle,
    /// The daemon key the handshake proved.
    pub daemon_key: PublicKey,
}

impl std::fmt::Debug for Connected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connected")
            .field("route", &self.route)
            .field("daemon_key", &self.daemon_key.key_id())
            .finish_non_exhaustive()
    }
}

/// What a pairing produced (5.3).
#[derive(Debug)]
pub struct PairOutcome {
    /// The new known-daemon entry (already saved in `daemons.json`).
    pub daemon: KnownDaemon,
    /// The role the daemon gave this device.
    pub role: Role,
    /// Present when the URI had `j` and `JoinFetch` succeeded (10).
    pub join: Option<JoinMaterial>,
}

/// The theme-sync join material fetched at pairing (mobile spec 10).
#[derive(Debug)]
pub struct JoinMaterial {
    /// The join secret from the URI's `j`.
    pub j: Secret,
    /// The invitation the wrap belongs to.
    pub inv_id: [u8; 16],
    /// The wrap from `JoinWrap`.
    pub wrap: SecretBytes,
}

/// What the caller does with a notice after [`DeviceAgent::on_notice`]
/// (7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeAction {
    /// Nothing to answer; keep going.
    Forward,
    /// Answer `RotationAck { next_key_id }` on the connection.
    Ack {
        /// The verified next key's id.
        next_key_id: [u8; 16],
    },
    /// `K_notify(epoch)` from this connection is stored: answer
    /// `NotifyEpochAck { epoch }` (sent only when the daemon granted
    /// `EPOCH_ACK`; supporter-services 10.2 as amended in Phase 7).
    AckEpoch {
        /// The epoch now held.
        epoch: u32,
    },
    /// Close the connection for good (an invalid rotation or epoch).
    Close {
        /// The host is marked "key changed" (6.5).
        key_changed: bool,
    },
}

/// Why an agent operation failed. Texts are this crate's own (never a
/// daemon's or a service's text, mobile spec 8.2 item 6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentError {
    /// A malformed URI, code, endpoint or argument.
    Invalid(String),
    /// Network, DNS or a timeout.
    Unreachable(String),
    /// The daemon presented a key other than the pin (6.5).
    KeyChanged,
    /// The invitation or ticket expired.
    Expired,
    /// The daemon refused.
    Refused(String),
    /// Already paired with this daemon under another key.
    Exists,
    /// A limit was reached.
    Limited,
    /// A state file is damaged or unwritable.
    Storage(String),
    /// The key store or signer failed (also W0's "not implemented").
    Platform(String),
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) => write!(f, "invalid: {m}"),
            Self::Unreachable(m) => write!(f, "host unreachable: {m}"),
            Self::KeyChanged => f.write_str("daemon key changed"),
            Self::Expired => f.write_str("expired"),
            Self::Refused(m) => write!(f, "refused: {m}"),
            Self::Exists => f.write_str("this host is already paired with another key"),
            Self::Limited => f.write_str("limit reached"),
            Self::Storage(m) => write!(f, "state file: {m}"),
            Self::Platform(m) => write!(f, "platform: {m}"),
        }
    }
}

impl std::error::Error for AgentError {}

/// The device agent (11.6). One per app process; `Send + Sync`, its
/// methods may run on several threads at once (one pairing at a time).
pub struct DeviceAgent {
    config: AgentConfig,
    signer: Arc<dyn KeySigner>,
    keys: Arc<dyn KeyStore>,
    /// `<state>/device/daemons.json`.
    known: known::KnownStore,
    /// A pairing runs.
    pairing: AtomicBool,
    /// The route that worked last per daemon in this process (7.3).
    last: Mutex<HashMap<KeyId, Route>>,
    /// The wall clock (Unix ms; invitation and ticket expiry).
    clock: fn() -> u64,
}

fn system_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DeviceAgent {
    fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    /// `<state>/device`.
    fn device_dir(&self) -> PathBuf {
        self.config.state_dir.join("device")
    }

    fn last_route(&self, daemon: &KeyId) -> Option<Route> {
        lock(&self.last).get(daemon).cloned()
    }

    fn remember_route(&self, daemon: KeyId, r: Route) {
        lock(&self.last).insert(daemon, r);
    }

    fn forget_route(&self, daemon: &KeyId) {
        lock(&self.last).remove(daemon);
    }
}

impl std::fmt::Debug for DeviceAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceAgent")
            .field("state_dir", &self.config.state_dir)
            .finish_non_exhaustive()
    }
}

impl DeviceAgent {
    /// An agent over the state directory, the device signer and the key
    /// store. Reads nothing yet (cheap; no network).
    pub fn new(
        c: AgentConfig,
        signer: Arc<dyn KeySigner>,
        keys: Arc<dyn KeyStore>,
    ) -> Result<Self, AgentError> {
        let known = known::KnownStore::new(&c.state_dir.join("device"));
        Ok(Self {
            config: c,
            signer,
            keys,
            known,
            pairing: AtomicBool::new(false),
            last: Mutex::new(HashMap::new()),
            clock: system_ms,
        })
    }

    /// The known daemons (`<state>/device/daemons.json`).
    pub fn known(&self) -> Result<KnownDaemons, AgentError> {
        self.known
            .load()
            .map_err(|e| AgentError::Storage(e.to_string()))
    }

    /// Pairs from a pairing URI (5.3 items 1, 2); with `join`, also fetches
    /// the join wrap when the URI carries `j` (10).
    pub fn pair_uri(
        &self,
        uri: &str,
        join: bool,
        deadline: Instant,
    ) -> Result<PairOutcome, AgentError> {
        pair::by_uri(self, uri, join, deadline)
    }

    /// Short-code step 1 (5.3 item 3): dials `endpoint` unpinned, sends
    /// nothing, and returns the daemon key id the handshake showed.
    pub fn pair_check(
        &self,
        endpoint: &str,
        short_code: &str,
        deadline: Instant,
    ) -> Result<[u8; 16], AgentError> {
        pair::check(self, endpoint, short_code, deadline)
    }

    /// Short-code step 2: dials again pinned to `expect` and sends the
    /// proof.
    pub fn pair_short(
        &self,
        endpoint: &str,
        short_code: &str,
        expect: [u8; 16],
        deadline: Instant,
    ) -> Result<PairOutcome, AgentError> {
        pair::by_short(self, endpoint, short_code, expect, deadline)
    }

    /// Dials a paired daemon (7.1, 7.3) under `pref`, trying `prefer`
    /// first.
    pub fn connect(
        &self,
        daemon: &KeyId,
        pref: RoutePref,
        prefer: Option<&Route>,
        deadline: Instant,
    ) -> Result<Connected, AgentError> {
        connect::connect(self, daemon, pref, prefer, deadline)
    }

    /// Handles a `DaemonRotation` or `NotifyEpoch` notice from a connection
    /// to `daemon` whose exporter is `exporter` (7.3).
    pub fn on_notice(
        &self,
        daemon: &KeyId,
        exporter: &ExporterHandle,
        n: DaemonNotice,
    ) -> NoticeAction {
        notice::on_notice(self, daemon, exporter, n)
    }

    /// The stored ticket's expiry (ms), if any.
    pub fn ticket_expiry(&self, daemon: &KeyId) -> Option<u64> {
        let current = match self.known.lookup(daemon) {
            Ok(Some(d)) => d.key.key_id(),
            _ => *daemon,
        };
        store::ticket(&*self.keys, &current).map(|t| t.exp_ms)
    }

    /// Renews the stored ticket over `conn` when less than 6 h remain
    /// (7.4: after each connection); `Ok(true)` when renewed.
    pub fn renew_ticket_if_due(
        &self,
        daemon: &KeyId,
        conn: &mut Connection,
        now_ms: u64,
    ) -> Result<bool, AgentError> {
        ticket::renew_if_due(self, daemon, conn, now_ms, RENEW_BELOW_MS)
    }

    /// Renews the stored ticket over `conn` when it expires within
    /// `within_ms` (7.4: the scheduled job's 12 h window); the renewed
    /// ticket's checks use the real `now_ms`. `Ok(true)` when renewed.
    pub fn renew_ticket_within(
        &self,
        daemon: &KeyId,
        conn: &mut Connection,
        now_ms: u64,
        within_ms: u64,
    ) -> Result<bool, AgentError> {
        ticket::renew_if_due(self, daemon, conn, now_ms, within_ms)
    }

    /// `K_notify` of `daemon` at `epoch`, from the key store.
    pub fn k_notify(&self, daemon: &KeyId, epoch: u32) -> Option<Zeroizing<[u8; 32]>> {
        store::k_notify(&*self.keys, daemon, epoch)
    }

    /// Forgets `daemon`: its known-daemon entry, `K_notify` entries and
    /// ticket (6.4).
    pub fn forget(&self, daemon: &KeyId) -> Result<(), AgentError> {
        let removed = self
            .known
            .remove(daemon)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        match removed {
            Some(d) => {
                store::forget(&*self.keys, &d.key.key_id(), d.notify_epoch);
                if let Some(n) = &d.next_key {
                    store::forget(&*self.keys, &n.key_id(), d.notify_epoch);
                }
                self.forget_route(&d.key.key_id());
            }
            None => store::forget(&*self.keys, daemon, 0),
        }
        self.forget_route(daemon);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
