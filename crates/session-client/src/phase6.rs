//! The Phase 6 requests of the attach protocol (`docs/specs/supporter-
//! services.md` 6.4; kinds, caps and bits in the session-proto crate's
//! `WIRE.md` 4.1 and 10): one typed wrapper on [`Connection`] per request a
//! client may send, the unpaired `PairRequest` flow, the daemon's
//! unprompted Phase 6 notices, and the key fingerprint of 7.6.
//!
//! Every wrapper
//! - refuses locally, sending nothing, a kind whose feature bit
//!   (`DEVICES`, `SERVICES`, `SYNC`) the daemon's `ServerHello` did not
//!   grant ([`RequestError::Unsupported`] names the feature; the encoder
//!   does not check bits, 6.4 as amended at J1), and any kind but
//!   `PairRequest` on an unpaired connection (5.1, 7.3);
//! - checks the caps the codec enforces before sending (a caller's mistake
//!   is [`RequestError::Invalid`], never a closed connection);
//! - validates the answer: a reply of another request, a field the codec
//!   refuses, or an answer that contradicts the request (a key whose id
//!   does not match, duplicates, a pairing URI longer than the daemon
//!   builds) closes the connection with `Error{Protocol}` as every other
//!   protocol violation does (threat model B2, client view) and is
//!   [`RequestError::Answer`]; texts are sanitised.
//!
//! Secrets (invitation secrets and URIs, tickets, proofs, join wraps,
//! service URLs with credentials, grants) never appear in `Debug`, in an
//! error or in a log line: they travel in [`Secret`] and [`SecretBytes`],
//! whose `Debug` is redacted. The proof of 7.3 needs the TLS exporter and
//! the pairing crate's HMAC, which the GUI may not link (3.5): the caller
//! that holds the TLS session computes it and [`Connection::pair`] takes
//! the finished bytes.

use std::collections::HashSet;
use std::time::Instant;

use hermitty_session_proto::msg::{
    ControlMsg, DeviceInfo, DeviceRole, IdentityWhich, InviteVia, Platform, ProofPurpose, Role,
    ServiceKind, ServiceState, SyncStatusInfo,
};
use hermitty_session_proto::{Encoder, Message, ProtoError, check_message, features, text};
use sha2::{Digest, Sha256};

use crate::{ClientError, Connection, HelloOptions, Timing};

// ------------------------------------------------------------------ features

/// A Phase 6 feature bit (6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Feature {
    /// Bit 10: pairing, the registry, rotation, `Dial`, `DaemonInfo`.
    Devices,
    /// Bit 11: service URLs and grants.
    Services,
    /// Bit 12: sync status, the join mailbox, managed rules.
    Sync,
}

impl Feature {
    /// The bit.
    #[must_use]
    pub const fn bit(self) -> u64 {
        match self {
            Self::Devices => features::DEVICES,
            Self::Services => features::SERVICES,
            Self::Sync => features::SYNC,
        }
    }

    /// The name `WIRE.md` gives it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Devices => "DEVICES",
            Self::Services => "SERVICES",
            Self::Sync => "SYNC",
        }
    }

    /// The feature a Phase 6 kind needs; `None` for every other kind.
    #[must_use]
    pub fn of(c: &ControlMsg) -> Option<Self> {
        match c.phase6_feature() {
            features::DEVICES => Some(Self::Devices),
            features::SERVICES => Some(Self::Services),
            features::SYNC => Some(Self::Sync),
            _ => None,
        }
    }

    /// The text of [`ClientError::Unsupported`] for a feature the daemon
    /// did not grant.
    #[must_use]
    pub const fn not_granted(self) -> &'static str {
        match self {
            Self::Devices => "the daemon did not grant the DEVICES feature",
            Self::Services => "the daemon did not grant the SERVICES feature",
            Self::Sync => "the daemon did not grant the SYNC feature",
        }
    }
}

/// [`ClientError::Unsupported`]'s text for an unpaired connection.
pub(crate) const UNPAIRED: &str = "an unpaired connection may send only a pairing request";

// ------------------------------------------------------------------- errors

/// Why a Phase 6 request failed.
#[derive(Debug)]
pub enum RequestError {
    /// The daemon's `ServerHello` did not grant this feature; nothing was
    /// sent.
    Unsupported(Feature),
    /// The connection is unpaired: only [`Connection::pair`] may be sent;
    /// nothing was sent.
    Unpaired,
    /// An argument is over a cap of the codec or malformed; nothing was
    /// sent and the connection is unchanged.
    Invalid(ProtoError),
    /// The daemon's answer broke the protocol; the connection was closed
    /// with `Error{Protocol}`.
    Answer(ProtoError),
    /// The transport, a refusal, a timeout, or the daemon's `Error`
    /// ([`ClientError::Daemon`]: `Forbidden` for a request the peer may
    /// not send, `Unsupported` for a daemon without the service).
    Client(ClientError),
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(x) => f.write_str(x.not_granted()),
            Self::Unpaired => f.write_str(UNPAIRED),
            Self::Invalid(e) => write!(f, "invalid request: {e}"),
            Self::Answer(e) => write!(f, "the daemon's answer broke the protocol: {e}"),
            Self::Client(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for RequestError {}

impl From<ClientError> for RequestError {
    fn from(e: ClientError) -> Self {
        Self::Client(e)
    }
}

impl From<RequestError> for ClientError {
    fn from(e: RequestError) -> Self {
        match e {
            RequestError::Unsupported(f) => Self::Unsupported(f.not_granted()),
            RequestError::Unpaired => Self::Unsupported(UNPAIRED),
            RequestError::Invalid(e) | RequestError::Answer(e) => Self::Protocol(e),
            RequestError::Client(e) => e,
        }
    }
}

// ------------------------------------------------------------------ secrets

/// A fixed-size secret (an invitation secret, a ticket, a proof): `Debug`
/// shows its length only.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret<const N: usize>(pub [u8; N]);

impl<const N: usize> Secret<N> {
    /// The bytes.
    #[must_use]
    pub fn expose(&self) -> &[u8; N] {
        &self.0
    }
}

impl<const N: usize> std::fmt::Debug for Secret<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{N} secret bytes>")
    }
}

/// A variable-size secret (a join wrap): `Debug` shows its length only.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(pub Vec<u8>);

impl SecretBytes {
    /// The bytes.
    #[must_use]
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} secret bytes>", self.0.len())
    }
}

/// Secret text (a pairing URI, which carries the invitation secret):
/// `Debug` shows its length only.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretText(pub String);

impl SecretText {
    /// The text.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} secret characters>", self.0.len())
    }
}

// ------------------------------------------------------------------- keys

/// A SEC1 uncompressed P-256 point.
pub const SEC1_LEN: usize = 65;
/// A broker ticket (8.4).
pub const TICKET_LEN: usize = 106;
/// A fixed-form P-256 signature.
pub const SIG_LEN: usize = 64;
/// The longest `Invitation.uri` a daemon builds (7.2 as amended at J1: a
/// device's `&j=` of 46 bytes keeps it within 1 024).
pub const INVITATION_URI_MAX: usize = 978;
/// `InviteCreate.ttl_s` bounds (7.1).
pub const INVITE_TTL_S: std::ops::RangeInclusive<u32> = 30..=600;
/// The longest `ManagedApply.doc` that travels: the whole body, its length
/// varint included, is one 1 MiB large control kind (`WIRE.md` 4.1).
pub const MANAGED_DOC_MAX: usize = (1 << 20) - 3;

/// The key id of a SEC1 point: the first 16 bytes of its SHA-256 (the
/// Phase 5 key-id format; 7.2).
#[must_use]
pub fn key_id(public: &[u8]) -> [u8; 16] {
    let h = Sha256::digest(public);
    let mut id = [0u8; 16];
    id.copy_from_slice(&h[..16]);
    id
}

/// The fingerprint the device and the daemon show for comparison (7.6,
/// decided at J1): `SHA256:` and the 16-byte key id in standard base64
/// (RFC 4648 section 4) without padding, 29 characters.
#[must_use]
pub fn fingerprint(key_id: &[u8; 16]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(29);
    out.push_str("SHA256:");
    for chunk in key_id.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        // 1 byte gives 2 symbols, 2 give 3, 3 give 4; no padding.
        for i in 0..=chunk.len() {
            let idx = (n >> (18 - 6 * i)) & 63;
            out.push(char::from(ALPHABET[idx as usize]));
        }
    }
    out
}

/// A copy of `v` as an array when it has exactly `N` bytes.
fn array<const N: usize>(what: &'static str, v: &[u8]) -> Result<[u8; N], ProtoError> {
    v.try_into().map_err(|_| ProtoError::Malformed(what))
}

/// A SEC1 uncompressed point (65 bytes starting with 4).
fn point(what: &'static str, v: &[u8]) -> Result<[u8; SEC1_LEN], ProtoError> {
    let p: [u8; SEC1_LEN] = array(what, v)?;
    if p[0] == 4 {
        Ok(p)
    } else {
        Err(ProtoError::Malformed(what))
    }
}

/// Machine text (URLs, addresses): refused when it holds a forbidden
/// character, since sanitising would change what it names.
fn machine(what: &'static str, v: &str, max: usize) -> Result<(), ProtoError> {
    if !v.is_empty() && text::is_clean(v, max) && !v.contains(char::is_whitespace) {
        Ok(())
    } else {
        Err(ProtoError::Malformed(what))
    }
}

// ----------------------------------------------------------------- requests

/// `InviteCreate` (7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InviteParams {
    /// The offered role (default read-write, ADR 0113).
    pub role: DeviceRole,
    /// Lifetime in seconds; clamped to 30 to 600 before sending (a value
    /// outside closes the connection at the daemon).
    pub ttl_s: u32,
    /// Paths offered.
    pub via: InviteVia,
    /// The showing device will deposit a join wrap (11.3).
    pub join: bool,
}

impl Default for InviteParams {
    fn default() -> Self {
        Self {
            role: DeviceRole::ReadWrite,
            ttl_s: 120,
            via: InviteVia {
                tls: true,
                broker: true,
            },
            join: false,
        }
    }
}

/// A broker route of an invitation (8.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// The broker's URL (no credential).
    pub url: String,
    /// The daemon's routing id.
    pub routing_id: [u8; 16],
    /// The ticket.
    pub ticket: Secret<TICKET_LEN>,
}

/// The answer to `InviteCreate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invitation {
    /// Id.
    pub inv_id: [u8; 16],
    /// The secret (shown only).
    pub secret: Secret<32>,
    /// Expiry (daemon clock, ms).
    pub expires_ms: u64,
    /// Direct endpoints.
    pub endpoints: Vec<String>,
    /// The broker route.
    pub broker: Option<Route>,
    /// The pairing URI of 7.2 without `j` (at most
    /// [`INVITATION_URI_MAX`] bytes; draw a QR only when it fits the QR
    /// crate's `MAX_BYTES`, else show the text and the short code).
    pub uri: SecretText,
}

/// A device's own pairing request (7.3), for [`Connection::pair`].
#[derive(Clone, PartialEq, Eq)]
pub struct PairArgs {
    /// The invitation id; the short form's is `inv_id[0..4] ‖ 0^12`
    /// (the pairing crate's `short_inv_id`).
    pub inv_id: [u8; 16],
    /// The device's name (at most 64 bytes; sanitised before sending).
    pub name: String,
    /// Its platform.
    pub platform: Platform,
    /// Its install id (4.1).
    pub install_id: [u8; 16],
    /// The proof of 7.3, computed by whoever holds the TLS session and the
    /// device key (`pair_proof` or `pair_proof_short` of the pairing
    /// crate).
    pub proof: Secret<32>,
}

impl std::fmt::Debug for PairArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairArgs")
            .field("inv_id", &"<redacted>")
            .field("name", &self.name)
            .field("platform", &self.platform)
            .field("proof", &self.proof)
            .finish_non_exhaustive()
    }
}

/// What a device stores after pairing (7.3 step 5), from `Paired` and the
/// hello. The daemon key, the endpoints and `K_notify` come from the
/// caller's TLS session and the invitation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    /// The role the device got.
    pub role: DeviceRole,
    /// The daemon's name (sanitised, at most 255 bytes).
    pub daemon_name: String,
    /// The `K_notify` epoch derived at pairing (10.2).
    pub notify_epoch: u32,
    /// A broker ticket when the daemon has a broker registration.
    pub ticket: Option<Secret<TICKET_LEN>>,
    /// The daemon key id from its `ServerHello`.
    pub daemon_key_id: Option<[u8; 16]>,
    /// The daemon's host label from its `ServerHello` (sanitised).
    pub host_label: String,
}

/// The SSH bootstrap (7.4), for [`Connection::enroll_over_ssh`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollArgs {
    /// The device key.
    pub public: [u8; SEC1_LEN],
    /// Name (at most 64 bytes).
    pub name: String,
    /// Platform.
    pub platform: Platform,
    /// Install id.
    pub install_id: [u8; 16],
    /// The device key's signature of 7.4 (`Proof` from the local daemon).
    pub sig: [u8; SIG_LEN],
}

/// The answer to `DeviceProof`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceProofReply {
    /// The device key.
    pub device_key: [u8; SEC1_LEN],
    /// Its signature.
    pub sig: [u8; SIG_LEN],
}

/// `DeviceSet`'s changes; at least one is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceChange {
    /// New name (at most 64 bytes).
    pub name: Option<String>,
    /// New role.
    pub role: Option<DeviceRole>,
    /// New expiry: `Some(None)` removes it.
    pub expires_ms: Option<Option<u64>>,
}

/// The answer to `WatchPaired` (10.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchPairedGrant {
    /// The watch's handle.
    pub handle: [u8; 16],
    /// The relay (untrusted).
    pub relay_url: String,
    /// The host id (16 lowercase hex digits).
    pub host_id: String,
    /// Heartbeat deadline (s).
    pub deadline_s: u32,
    /// The `K_notify` epoch.
    pub epoch: u32,
}

/// The answer to `TicketRenew` (8.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TicketIssued {
    /// The ticket.
    pub ticket: Secret<TICKET_LEN>,
    /// The broker URL.
    pub broker_url: String,
}

/// An identity key (`IdentityKey`), its id checked against the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityKey {
    /// Key id.
    pub key_id: [u8; 16],
    /// The SEC1 point.
    pub public: [u8; SEC1_LEN],
}

/// The answer to `DaemonInfo` (13.4); `listen`, `broker` and `counters`
/// are `None` for a non-admin peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonInfo {
    /// The daemon's application version (sanitised).
    pub app_version: String,
    /// Its identity's key id.
    pub daemon_key_id: Option<[u8; 16]>,
    /// Its install id.
    pub install_id: [u8; 16],
    /// The TLS listener's address (sanitised).
    pub listen: Option<String>,
    /// The broker link (texts sanitised).
    pub broker: Option<hermitty_session_proto::msg::BrokerState>,
    /// Failure counters.
    pub counters: Option<hermitty_session_proto::msg::DaemonCounters>,
}

/// The answer to `ServiceStatus` (9.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    /// The URL with its credential redacted (sanitised).
    pub url_redacted: String,
    /// The grant's expiry (ms).
    pub grant_exp_ms: Option<u64>,
    /// State.
    pub state: ServiceState,
    /// The service's last reason (sanitised).
    pub reason: Option<String>,
}

/// What `PairVia` pairs with (7.2, 7.6; J2).
#[derive(Clone, PartialEq, Eq)]
pub enum PairTarget {
    /// The pairing URI as pasted or scanned (a secret: it carries the
    /// invitation secret).
    Uri(SecretText),
    /// The daemon's address as typed (`ip:port` or `[ipv6]:port`) and the
    /// short code (a secret).
    ShortCode {
        /// The address.
        endpoint: String,
        /// The short code.
        code: SecretText,
    },
}

impl std::fmt::Debug for PairTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Uri(u) => f.debug_tuple("Uri").field(u).finish(),
            Self::ShortCode { endpoint, code } => f
                .debug_struct("ShortCode")
                .field("endpoint", endpoint)
                .field("code", code)
                .finish(),
        }
    }
}

/// The answer to `PairVia` (J2): never a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairedVia {
    /// Paired: the daemon this desktop's local daemon now pins.
    Paired {
        /// The remote daemon's key id (show [`fingerprint`]).
        daemon_key_id: [u8; 16],
        /// Its name (sanitised).
        daemon_name: String,
        /// The role this device got.
        role: DeviceRole,
    },
    /// The short form's first step (7.6): compare this key's fingerprint
    /// with the one the daemon shows, then ask again with
    /// `expect_key_id`. Nothing was sent to the daemon.
    Check {
        /// The presented daemon key's id.
        daemon_key_id: [u8; 16],
    },
}

/// The answer to `RotateDaemonKey` (7.7; J2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaemonKeyRotation {
    /// The key the daemon presents now.
    pub current_key_id: [u8; 16],
    /// The announced next key, while a rotation runs.
    pub next_key_id: Option<[u8; 16]>,
    /// When it was announced (ms).
    pub announced_ms: Option<u64>,
    /// Registered devices that acknowledged it.
    pub acked: u32,
    /// Registered devices.
    pub devices: u32,
    /// The switch may happen now.
    pub due: bool,
}

/// The answer to `GrantNeeds` (9.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantNeeds {
    /// The daemon's install id.
    pub install_id: [u8; 16],
    /// The daemon key.
    pub daemon_key: [u8; SEC1_LEN],
    /// Its platform.
    pub platform: Platform,
    /// Services it wants grants for (no duplicates).
    pub wanted: Vec<ServiceKind>,
}

/// A daemon this device paired with (`KnownDaemons`; 6.5, 15 "Connect").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownDaemon {
    /// Its key id (of `daemon_key`).
    pub key_id: [u8; 16],
    /// The pinned key.
    pub daemon_key: [u8; SEC1_LEN],
    /// The announced next key's id while it rotates (7.7).
    pub next_key_id: Option<[u8; 16]>,
    /// Its name (sanitised; untrusted).
    pub name: String,
    /// Its direct endpoints.
    pub endpoints: Vec<String>,
    /// Its hosted route: broker URL (without credential) and routing id.
    pub broker: Option<(String, [u8; 16])>,
    /// This device's role there.
    pub role: DeviceRole,
    /// "Daemon key changed": the presented key's id when known, and when
    /// (ms; 0 when the local daemon held the mark in memory only).
    pub key_changed: Option<(Option<[u8; 16]>, u64)>,
}

impl KnownDaemon {
    /// The `Dial` target of its first direct endpoint.
    #[must_use]
    pub fn direct(&self) -> Option<hermitty_session_proto::msg::DialTarget> {
        self.endpoints
            .first()
            .map(|e| hermitty_session_proto::msg::DialTarget::Tls {
                addr: e.clone(),
                daemon_key: self.daemon_key.to_vec(),
            })
    }

    /// The `Dial` target of its hosted route (the ticket the local daemon
    /// stored at pairing: an empty one).
    #[must_use]
    pub fn hosted(&self) -> Option<hermitty_session_proto::msg::DialTarget> {
        self.broker
            .as_ref()
            .map(|(url, rid)| hermitty_session_proto::msg::DialTarget::Broker {
                url: url.clone(),
                routing_id: *rid,
                daemon_key: self.daemon_key.to_vec(),
                ticket: Vec::new(),
            })
    }
}

/// The answer to `RotateOwnKey` (7.7; `devices rotate-key`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnKeyRotation {
    /// The device key still used for daemons not yet moved.
    pub current_key_id: [u8; 16],
    /// The pending next key (`None` once the rotation finished).
    pub next_key_id: Option<[u8; 16]>,
    /// Per known daemon: id, name (sanitised) and outcome (reasons
    /// sanitised).
    pub results: Vec<([u8; 16], String, hermitty_session_proto::msg::OwnKeyOutcome)>,
    /// The next key replaced the identity in this run.
    pub finished: bool,
}

/// The answer to `BrokerLinkStatus` (8.6, 9.4); texts sanitised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerLinkStatus {
    /// The link's state.
    pub state: hermitty_session_proto::msg::BrokerState,
    /// Named limits as the broker announced them.
    pub limits: Vec<(String, u64)>,
    /// The latest refusal that did not end the registration.
    pub last_refusal: Option<(String, Option<String>)>,
    /// Why the link does not run as configured.
    pub error: Option<String>,
}

/// The answer to `JoinMint` (7.5, 11.3): the join secret and the wrap,
/// both secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinMaterial {
    /// `j` (goes only into the pairing URI).
    pub secret: Secret<32>,
    /// The wrap (for `JoinDeposit` on the inviting daemon).
    pub wrap: SecretBytes,
}

/// An unprompted Phase 6 message the daemon sent while this connection
/// waited for a reply (7.7, 10.2). [`Connection::take_notices`] hands them
/// out; nothing here verifies signatures (no cryptography in this crate).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonNotice {
    /// `DaemonRotation`: the daemon's next key, signed by both keys.
    Rotation {
        /// The next key.
        next_public: [u8; SEC1_LEN],
        /// The current key's signature.
        sig_old: [u8; SIG_LEN],
        /// The next key's signature.
        sig_next: [u8; SIG_LEN],
    },
    /// `NotifyEpoch`: a new `K_notify` epoch.
    NotifyEpoch(u32),
}

/// How long `RotateOwnKey` may take: the local daemon dials each known
/// daemon in turn (a few at once), each with its step limits.
pub const OWN_KEY_ROTATION_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

/// Notices kept until taken (older ones are dropped).
pub(crate) const NOTICES_MAX: usize = 16;

/// A `DaemonRotation` or `NotifyEpoch` as a notice; `None` for other
/// messages. The codec checked the lengths.
pub(crate) fn notice(m: &ControlMsg) -> Option<DaemonNotice> {
    match m {
        ControlMsg::DaemonRotation {
            next_public,
            sig_old,
            sig_next,
        } => Some(DaemonNotice::Rotation {
            next_public: array("daemon key", next_public).ok()?,
            sig_old: array("signature", sig_old).ok()?,
            sig_next: array("signature", sig_next).ok()?,
        }),
        ControlMsg::NotifyEpoch { epoch } => Some(DaemonNotice::NotifyEpoch(*epoch)),
        _ => None,
    }
}

// --------------------------------------------------------------- validation

/// Answer validators: pure functions of the reply (and of what was asked),
/// shared with the fuzz target. Each returns the typed answer or the
/// violation that closes the connection.
pub mod answer {
    use super::{
        DaemonInfo, DeviceProofReply, GrantNeeds, HashSet, IdentityKey, Invitation, InviteVia,
        Paired, Route, Secret, ServiceStatus, TicketIssued, WatchPairedGrant, array, key_id,
        machine, point,
    };
    use super::{DeviceInfo, INVITATION_URI_MAX, ProtoError, SyncStatusInfo, text};
    use hermitty_session_proto::msg::{BrokerState, ControlMsg as C};

    const WRONG: ProtoError = ProtoError::Malformed("a reply of another request");

    /// `Invitation` for an `InviteCreate` that asked for `via`.
    pub fn invitation(m: C, via: InviteVia) -> Result<Invitation, ProtoError> {
        let C::Invitation {
            inv_id,
            secret,
            expires_ms,
            endpoints,
            broker,
            uri,
        } = m
        else {
            return Err(WRONG);
        };
        let prefix = format!("{}:v1?", hermitty_brand::PAIR_URI_SCHEME);
        if uri.len() > INVITATION_URI_MAX
            || !uri.is_ascii()
            || !uri.starts_with(&prefix)
            || uri.contains("&j=")
        {
            return Err(ProtoError::Malformed("invitation URI"));
        }
        machine("invitation URI", &uri, INVITATION_URI_MAX)?;
        for e in &endpoints {
            machine("invitation endpoint", e, 255)?;
        }
        if (!via.tls && !endpoints.is_empty()) || (!via.broker && broker.is_some()) {
            return Err(ProtoError::Malformed("an invitation path not asked for"));
        }
        if endpoints.is_empty() && broker.is_none() {
            return Err(ProtoError::Malformed("an invitation without a path"));
        }
        let broker = match broker {
            Some(b) => {
                machine("broker URL", &b.url, 2048)?;
                Some(Route {
                    url: b.url,
                    routing_id: b.routing_id,
                    ticket: Secret(array("ticket", &b.ticket)?),
                })
            }
            None => None,
        };
        Ok(Invitation {
            inv_id,
            secret: Secret(secret),
            expires_ms,
            endpoints,
            broker,
            uri: super::SecretText(uri),
        })
    }

    /// `Paired` (for `PairRequest` and `EnrollOverSsh`), completed with
    /// the hello's key id and host label.
    pub fn paired(
        m: C,
        daemon_key_id: Option<[u8; 16]>,
        host_label: &str,
    ) -> Result<Paired, ProtoError> {
        let C::Paired {
            role,
            daemon_name,
            notify_epoch,
            ticket,
        } = m
        else {
            return Err(WRONG);
        };
        let ticket = match ticket {
            Some(t) => Some(Secret(array("ticket", &t)?)),
            None => None,
        };
        Ok(Paired {
            role,
            daemon_name: text::sanitize(&daemon_name, text::HOST_LABEL_MAX),
            notify_epoch,
            ticket,
            daemon_key_id,
            host_label: text::sanitize(host_label, text::HOST_LABEL_MAX),
        })
    }

    /// `Proof` (for `DeviceProof`).
    pub fn proof(m: C) -> Result<DeviceProofReply, ProtoError> {
        let C::Proof { device_key, sig } = m else {
            return Err(WRONG);
        };
        Ok(DeviceProofReply {
            device_key: point("device key", &device_key)?,
            sig: array("signature", &sig)?,
        })
    }

    /// `Devices` (for `DevicesList`): unique key ids, at most one entry of
    /// this device, and only that one for a non-admin; texts sanitised.
    pub fn devices(m: C, admin: bool) -> Result<Vec<DeviceInfo>, ProtoError> {
        let C::Devices { mut devices } = m else {
            return Err(WRONG);
        };
        let mut ids = HashSet::new();
        if !devices.iter().all(|d| ids.insert(d.key_id)) {
            return Err(ProtoError::Malformed("devices: a key id twice"));
        }
        if devices.iter().filter(|d| d.this_device).count() > 1 {
            return Err(ProtoError::Malformed("devices: two entries of this device"));
        }
        if !admin && devices.len() > 1 {
            return Err(ProtoError::Malformed(
                "devices: other devices' entries for a non-admin",
            ));
        }
        for d in &mut devices {
            d.name = text::sanitize(&d.name, text::NAME_MAX);
            d.added_by = text::sanitize(&d.added_by, 64);
        }
        Ok(devices)
    }

    /// `Nonce` (for `EnrollNonce`).
    pub fn nonce(m: C) -> Result<[u8; 32], ProtoError> {
        match m {
            C::Nonce { nonce } => Ok(nonce),
            _ => Err(WRONG),
        }
    }

    /// `WatchPairedGranted` (for `WatchPaired`).
    pub fn watch_paired(m: C) -> Result<WatchPairedGrant, ProtoError> {
        let C::WatchPairedGranted {
            handle,
            relay_url,
            host_id,
            deadline_s,
            epoch,
        } = m
        else {
            return Err(WRONG);
        };
        machine("relay URL", &relay_url, 2048)?;
        if host_id.len() != 16
            || !host_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ProtoError::Malformed("host id"));
        }
        Ok(WatchPairedGrant {
            handle,
            relay_url,
            host_id,
            deadline_s,
            epoch,
        })
    }

    /// `TicketIssued` (for `TicketRenew`).
    pub fn ticket(m: C) -> Result<TicketIssued, ProtoError> {
        let C::TicketIssued { ticket, broker_url } = m else {
            return Err(WRONG);
        };
        machine("broker URL", &broker_url, 2048)?;
        Ok(TicketIssued {
            ticket: Secret(array("ticket", &ticket)?),
            broker_url,
        })
    }

    /// `IdentityKey` (for `IdentityRequest2`): the id must be the key's.
    pub fn identity(m: C) -> Result<IdentityKey, ProtoError> {
        let C::IdentityKey { key_id: id, public } = m else {
            return Err(WRONG);
        };
        let public = point("identity key", &public)?;
        if key_id(&public) != id {
            return Err(ProtoError::Malformed(
                "identity key: a key id of another key",
            ));
        }
        Ok(IdentityKey { key_id: id, public })
    }

    /// `DaemonInfoReply` (for `DaemonInfo`); texts sanitised.
    pub fn daemon_info(m: C) -> Result<DaemonInfo, ProtoError> {
        let C::DaemonInfoReply {
            app_version,
            daemon_key_id,
            install_id,
            listen,
            broker,
            counters,
        } = m
        else {
            return Err(WRONG);
        };
        let broker = broker.map(|b| match b {
            BrokerState::Refused { reason, limit } => BrokerState::Refused {
                reason: text::sanitize(&reason, 256),
                limit: limit.map(|l| text::sanitize(&l, text::NAME_MAX)),
            },
            b => b,
        });
        Ok(DaemonInfo {
            app_version: text::sanitize(&app_version, text::NAME_MAX),
            daemon_key_id,
            install_id,
            listen: listen.map(|l| text::sanitize(&l, 255)),
            broker,
            counters,
        })
    }

    /// `ServiceStatusReply` (for `ServiceStatus`); texts sanitised.
    pub fn service_status(m: C) -> Result<ServiceStatus, ProtoError> {
        let C::ServiceStatusReply {
            url_redacted,
            grant_exp_ms,
            state,
            reason,
        } = m
        else {
            return Err(WRONG);
        };
        Ok(ServiceStatus {
            url_redacted: text::sanitize(&url_redacted, 2048),
            grant_exp_ms,
            state,
            reason: reason.map(|r| text::sanitize(&r, 256)),
        })
    }

    /// `GrantNeedsReply` (for `GrantNeeds`): a SEC1 key, no service twice.
    pub fn grant_needs(m: C) -> Result<GrantNeeds, ProtoError> {
        let C::GrantNeedsReply {
            install_id,
            daemon_key,
            platform,
            wanted,
        } = m
        else {
            return Err(WRONG);
        };
        let mut seen = HashSet::new();
        if !wanted.iter().all(|s| seen.insert(*s)) {
            return Err(ProtoError::Malformed("grant needs: a service twice"));
        }
        Ok(GrantNeeds {
            install_id,
            daemon_key: point("daemon key", &daemon_key)?,
            platform,
            wanted,
        })
    }

    /// `SyncStatusReply` (for `SyncStatus`); the error text sanitised.
    pub fn sync_status(m: C) -> Result<SyncStatusInfo, ProtoError> {
        let C::SyncStatusReply(mut i) = m else {
            return Err(WRONG);
        };
        i.error = i.error.map(|e| text::sanitize(&e, 1024));
        Ok(i)
    }

    /// `JoinWrap` (for `JoinFetch`): not empty.
    pub fn join_wrap(m: C) -> Result<super::SecretBytes, ProtoError> {
        match m {
            C::JoinWrap { wrap } if !wrap.is_empty() => Ok(super::SecretBytes(wrap)),
            C::JoinWrap { .. } => Err(ProtoError::Malformed("an empty join wrap")),
            _ => Err(WRONG),
        }
    }

    /// `ManagedApplied` (for `ManagedApply`); names sanitised.
    pub fn managed_applied(m: C) -> Result<Vec<String>, ProtoError> {
        match m {
            C::ManagedApplied { missing_secrets } => Ok(missing_secrets
                .iter()
                .map(|s| text::sanitize(s, text::NAME_MAX))
                .collect()),
            _ => Err(WRONG),
        }
    }

    /// `PairedVia` or `PairViaCheck` (for `PairVia`): a check only when
    /// the caller sent no expected key (the short form's first step), and
    /// a paired key equal to the expected one when it did.
    pub fn paired_via(
        m: C,
        expect_key_id: Option<[u8; 16]>,
    ) -> Result<super::PairedVia, ProtoError> {
        match m {
            C::PairedVia {
                daemon_key_id,
                daemon_name,
                role,
            } => {
                if expect_key_id.is_some_and(|e| e != daemon_key_id) {
                    return Err(ProtoError::Malformed(
                        "paired with another key than confirmed",
                    ));
                }
                Ok(super::PairedVia::Paired {
                    daemon_key_id,
                    daemon_name: text::sanitize(&daemon_name, text::HOST_LABEL_MAX),
                    role,
                })
            }
            C::PairViaCheck { daemon_key_id } if expect_key_id.is_none() => {
                Ok(super::PairedVia::Check { daemon_key_id })
            }
            C::PairViaCheck { .. } => Err(ProtoError::Malformed(
                "a key check after the key was confirmed",
            )),
            _ => Err(WRONG),
        }
    }

    /// `DaemonKeyRotation` (for `RotateDaemonKey`): at most as many
    /// acknowledgements as devices; a next key only with its announcement.
    pub fn daemon_key_rotation(m: C) -> Result<super::DaemonKeyRotation, ProtoError> {
        let C::DaemonKeyRotation {
            current_key_id,
            next_key_id,
            announced_ms,
            acked,
            devices,
            due,
        } = m
        else {
            return Err(WRONG);
        };
        if acked > devices || next_key_id.is_some() != announced_ms.is_some() {
            return Err(ProtoError::Malformed("daemon key rotation"));
        }
        if next_key_id == Some(current_key_id) {
            return Err(ProtoError::Malformed("daemon key rotation to the same key"));
        }
        Ok(super::DaemonKeyRotation {
            current_key_id,
            next_key_id,
            announced_ms,
            acked,
            devices,
            due,
        })
    }

    /// `RecoveryCode` (for `SyncRecovery`): printable ASCII, not empty.
    pub fn recovery_code(m: C) -> Result<super::SecretText, ProtoError> {
        match m {
            C::RecoveryCode { recovery_code }
                if !recovery_code.is_empty()
                    && recovery_code.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                Ok(super::SecretText(recovery_code))
            }
            C::RecoveryCode { .. } => Err(ProtoError::Malformed("recovery code")),
            _ => Err(WRONG),
        }
    }

    /// `SyncInviteUri` (for `SyncInvite`): printable ASCII, not empty.
    pub fn sync_invite_uri(m: C) -> Result<super::SecretText, ProtoError> {
        match m {
            C::SyncInviteUri { uri }
                if !uri.is_empty() && uri.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                Ok(super::SecretText(uri))
            }
            C::SyncInviteUri { .. } => Err(ProtoError::Malformed("join URI")),
            _ => Err(WRONG),
        }
    }

    /// `KnownDaemonList` (for `KnownDaemons`): SEC1 keys, texts
    /// sanitised.
    pub fn known_daemons(m: C) -> Result<Vec<super::KnownDaemon>, ProtoError> {
        let C::KnownDaemonList { daemons } = m else {
            return Err(WRONG);
        };
        daemons
            .into_iter()
            .map(|d| {
                let daemon_key = point("daemon key", &d.daemon_key)?;
                Ok(super::KnownDaemon {
                    key_id: key_id(&daemon_key),
                    daemon_key,
                    next_key_id: d.next_key_id,
                    name: text::sanitize(&d.name, 255),
                    endpoints: d
                        .endpoints
                        .iter()
                        .map(|e| text::sanitize(e, 255))
                        .collect(),
                    broker: d.broker.map(|b| (text::sanitize(&b.url, 2048), b.routing_id)),
                    role: d.role,
                    key_changed: d.key_changed.map(|k| (k.presented_key_id, k.at_ms)),
                })
            })
            .collect()
    }

    /// `OwnKeyRotation` (for `RotateOwnKey`); texts sanitised.
    pub fn own_key_rotation(m: C) -> Result<super::OwnKeyRotation, ProtoError> {
        use hermitty_session_proto::msg::OwnKeyOutcome as O;
        let C::OwnKeyRotation {
            current_key_id,
            next_key_id,
            results,
            finished,
        } = m
        else {
            return Err(WRONG);
        };
        Ok(super::OwnKeyRotation {
            current_key_id,
            next_key_id,
            results: results
                .into_iter()
                .map(|r| {
                    let outcome = match r.outcome {
                        O::Unreachable { reason } => O::Unreachable {
                            reason: text::sanitize(&reason, 256),
                        },
                        O::Refused { reason } => O::Refused {
                            reason: text::sanitize(&reason, 256),
                        },
                        o => o,
                    };
                    (r.daemon_key_id, text::sanitize(&r.name, 255), outcome)
                })
                .collect(),
            finished,
        })
    }

    /// `BrokerLinkStatusReply` (for `BrokerLinkStatus`); texts sanitised.
    pub fn broker_link_status(m: C) -> Result<super::BrokerLinkStatus, ProtoError> {
        let C::BrokerLinkStatusReply {
            state,
            limits,
            last_refusal,
            error,
        } = m
        else {
            return Err(WRONG);
        };
        let state = match state {
            BrokerState::Refused { reason, limit } => BrokerState::Refused {
                reason: text::sanitize(&reason, 256),
                limit: limit.map(|l| text::sanitize(&l, text::NAME_MAX)),
            },
            s => s,
        };
        Ok(super::BrokerLinkStatus {
            state,
            limits: limits
                .into_iter()
                .map(|l| (text::sanitize(&l.name, 64), l.value))
                .collect(),
            last_refusal: last_refusal.map(|(r, l)| {
                (
                    text::sanitize(&r, 256),
                    l.map(|l| text::sanitize(&l, text::NAME_MAX)),
                )
            }),
            error: error.map(|e| text::sanitize(&e, 256)),
        })
    }

    /// `JoinMinted` (for `JoinMint`): a 32-byte secret and a non-empty wrap.
    pub fn join_minted(m: C) -> Result<super::JoinMaterial, ProtoError> {
        match m {
            C::JoinMinted { secret, wrap } if !wrap.is_empty() => Ok(super::JoinMaterial {
                secret: super::Secret(array("join secret", &secret)?),
                wrap: super::SecretBytes(wrap),
            }),
            C::JoinMinted { .. } => Err(ProtoError::Malformed("join wrap")),
            _ => Err(WRONG),
        }
    }

    /// `Done` (for the requests answered with it).
    pub fn done(m: &C) -> Result<(), ProtoError> {
        match m {
            C::Done => Ok(()),
            _ => Err(WRONG),
        }
    }
}

// ------------------------------------------------------------- the wrappers

impl Connection {
    /// Runs the hello exchange on a TLS or broker transport whose client
    /// key the daemon does not know yet (7.3): the connection may send only
    /// [`Connection::pair`] until it succeeds. Offer `DEVICES` (and `SYNC`
    /// to fetch a join wrap afterwards) in `h`.
    pub fn open_unpaired(
        t: Box<dyn hermitty_session_transport::Transport>,
        h: HelloOptions,
        timing: Timing,
    ) -> Result<Self, ClientError> {
        let mut c = Self::open_with(t, h, timing)?;
        c.unpaired = true;
        Ok(c)
    }

    /// Whether this connection is unpaired (opened with
    /// [`Connection::open_unpaired`] and not yet paired).
    #[must_use]
    pub fn is_unpaired(&self) -> bool {
        self.unpaired
    }

    /// The unpaired flow of 7.3 in one call: the hello on `t`, then
    /// `PairRequest`; returns the connection (now an ordinary paired
    /// connection with the role the daemon gave) and what the device
    /// stores.
    pub fn pair_over(
        t: Box<dyn hermitty_session_transport::Transport>,
        h: HelloOptions,
        timing: Timing,
        args: &PairArgs,
    ) -> Result<(Self, Paired), RequestError> {
        let mut c = Self::open_unpaired(t, h, timing)?;
        let p = c.pair(args)?;
        Ok((c, p))
    }

    /// `PairRequest` (7.3; `DEVICES`; an unpaired TLS or broker peer). On
    /// success the connection continues as a paired one: its
    /// [`crate::ServerInfo`]'s `admin` and `role_ceiling` follow the role
    /// the daemon gave. A failed proof is `Daemon{Forbidden}` and the
    /// daemon closes.
    pub fn pair(&mut self, a: &PairArgs) -> Result<Paired, RequestError> {
        let name = cap_text("device name", &a.name, text::NAME_MAX)?;
        let r = self.request6(ControlMsg::PairRequest {
            inv_id: a.inv_id,
            name,
            platform: a.platform,
            install_id: a.install_id,
            proof: *a.proof.expose(),
        })?;
        let (id, label) = (self.server.daemon_key_id, self.server.host_label.clone());
        let p = self.answer(r, |m| answer::paired(m, id, &label))?;
        self.unpaired = false;
        self.server.admin = p.role == DeviceRole::Admin;
        self.server.role_ceiling = if p.role == DeviceRole::ReadOnly {
            Role::ReadOnly
        } else {
            Role::ReadWrite
        };
        Ok(p)
    }

    /// `InviteCreate` (7.1; `DEVICES`; admin). `ttl_s` is clamped to 30 to
    /// 600.
    pub fn invite(&mut self, p: InviteParams) -> Result<Invitation, RequestError> {
        let r = self.request6(ControlMsg::InviteCreate {
            role: p.role,
            ttl_s: p.ttl_s.clamp(*INVITE_TTL_S.start(), *INVITE_TTL_S.end()),
            via: p.via,
            join: p.join,
        })?;
        self.answer(r, |m| answer::invitation(m, p.via))
    }

    /// `InviteCancel` (`DEVICES`; admin).
    pub fn invite_cancel(&mut self, inv_id: [u8; 16]) -> Result<(), RequestError> {
        self.done(ControlMsg::InviteCancel { inv_id })
    }

    /// `JoinDeposit` (11.3; `SYNC`; admin): the wrap is 1 to 256 bytes.
    pub fn join_deposit(&mut self, inv_id: [u8; 16], wrap: &[u8]) -> Result<(), RequestError> {
        if wrap.is_empty() {
            return Err(RequestError::Invalid(ProtoError::Malformed(
                "an empty join wrap",
            )));
        }
        self.done(ControlMsg::JoinDeposit {
            inv_id,
            wrap: wrap.to_vec(),
        })
    }

    /// `DeviceAdd` (7.5; `DEVICES`; admin).
    pub fn device_add(
        &mut self,
        public: &[u8; SEC1_LEN],
        name: &str,
        platform: Platform,
        role: DeviceRole,
    ) -> Result<(), RequestError> {
        point("device key", public).map_err(RequestError::Invalid)?;
        let name = cap_text("device name", name, text::NAME_MAX)?;
        self.done(ControlMsg::DeviceAdd {
            public: public.to_vec(),
            name,
            platform,
            role,
        })
    }

    /// `DeviceProof` (7.4; `DEVICES`; a local admin peer only).
    pub fn device_proof(
        &mut self,
        purpose: ProofPurpose,
    ) -> Result<DeviceProofReply, RequestError> {
        let r = self.request6(ControlMsg::DeviceProof { purpose })?;
        self.answer(r, answer::proof)
    }

    /// `DevicesList` (`DEVICES`; admin; a non-admin gets its own entry
    /// only).
    pub fn devices(&mut self) -> Result<Vec<DeviceInfo>, RequestError> {
        let r = self.request6(ControlMsg::DevicesList)?;
        let admin = self.server.admin;
        self.answer(r, |m| answer::devices(m, admin))
    }

    /// `DeviceSet` (`DEVICES`; admin): at least one change.
    pub fn device_set(&mut self, key_id: [u8; 16], c: DeviceChange) -> Result<(), RequestError> {
        if c.name.is_none() && c.role.is_none() && c.expires_ms.is_none() {
            return Err(RequestError::Invalid(ProtoError::Malformed(
                "a device change without a change",
            )));
        }
        let name = match &c.name {
            Some(n) => Some(cap_text("device name", n, text::NAME_MAX)?),
            None => None,
        };
        self.done(ControlMsg::DeviceSet {
            key_id,
            name,
            role: c.role,
            expires_ms: c.expires_ms,
        })
    }

    /// `DeviceRevoke` (4.4; `DEVICES`; admin): answered after the
    /// device's connections closed.
    pub fn revoke(&mut self, key_id: [u8; 16]) -> Result<(), RequestError> {
        self.done(ControlMsg::DeviceRevoke { key_id })
    }

    /// `EnrollNonce` (7.4; `DEVICES`; a local or SSH peer).
    pub fn enroll_nonce(&mut self) -> Result<[u8; 32], RequestError> {
        let r = self.request6(ControlMsg::EnrollNonce)?;
        self.answer(r, answer::nonce)
    }

    /// `EnrollOverSsh` (7.4; `DEVICES`; a local or SSH peer).
    pub fn enroll_over_ssh(&mut self, a: &EnrollArgs) -> Result<Paired, RequestError> {
        point("device key", &a.public).map_err(RequestError::Invalid)?;
        let name = cap_text("device name", &a.name, text::NAME_MAX)?;
        let r = self.request6(ControlMsg::EnrollOverSsh {
            public: a.public.to_vec(),
            name,
            platform: a.platform,
            install_id: a.install_id,
            sig: a.sig.to_vec(),
        })?;
        let (id, label) = (self.server.daemon_key_id, self.server.host_label.clone());
        self.answer(r, |m| answer::paired(m, id, &label))
    }

    /// `RotateDeviceKey` (7.7; `DEVICES`; a paired device, for its own
    /// key).
    pub fn rotate_device_key(
        &mut self,
        new_public: &[u8; SEC1_LEN],
        sig_new: &[u8; SIG_LEN],
    ) -> Result<(), RequestError> {
        point("device key", new_public).map_err(RequestError::Invalid)?;
        self.done(ControlMsg::RotateDeviceKey {
            new_public: new_public.to_vec(),
            sig_new: sig_new.to_vec(),
        })
    }

    /// `RotationAck` (7.7; `DEVICES`): the next daemon key is stored as a
    /// second pin. No answer.
    pub fn rotation_ack(&mut self, next_key_id: [u8; 16]) -> Result<(), RequestError> {
        let c = ControlMsg::RotationAck { next_key_id };
        self.gate6(&c)?;
        self.wire.control(c);
        Ok(())
    }

    /// `WatchPaired` (10.2; `DEVICES`; a paired device, for itself).
    pub fn watch_paired(&mut self, push: bool) -> Result<WatchPairedGrant, RequestError> {
        let r = self.request6(ControlMsg::WatchPaired { push })?;
        self.answer(r, answer::watch_paired)
    }

    /// `PushTarget` (10.3; `DEVICES`; a paired device, for itself).
    pub fn push_target(
        &mut self,
        push_id: [u8; 16],
        relay_url: &str,
        enabled: bool,
    ) -> Result<(), RequestError> {
        machine("relay URL", relay_url, 2048).map_err(RequestError::Invalid)?;
        self.done(ControlMsg::PushTarget {
            push_id,
            relay_url: relay_url.to_owned(),
            enabled,
        })
    }

    /// `TicketRenew` (8.4; `DEVICES`; a paired device, for itself;
    /// `Daemon{Unsupported}` without a broker registration).
    pub fn ticket_renew(&mut self) -> Result<TicketIssued, RequestError> {
        let r = self.request6(ControlMsg::TicketRenew)?;
        self.answer(r, answer::ticket)
    }

    /// `IdentityRequest2` (4.1; `DEVICES`; admin): the key id is checked
    /// against the key.
    pub fn identity(&mut self, which: IdentityWhich) -> Result<IdentityKey, RequestError> {
        let r = self.request6(ControlMsg::IdentityRequest2 { which })?;
        self.answer(r, answer::identity)
    }

    /// `DaemonInfo` (13.4; `DEVICES`; any peer; the admin-only fields are
    /// `None` for others).
    pub fn daemon_info(&mut self) -> Result<DaemonInfo, RequestError> {
        let r = self.request6(ControlMsg::DaemonInfo)?;
        self.answer(r, answer::daemon_info)
    }

    /// `ServiceSet` (9.5; `SERVICES`; an admin on a local or SSH peer
    /// only). The URL carries the credential: it is never in an error.
    pub fn service_set(&mut self, service: ServiceKind, url: &str) -> Result<(), RequestError> {
        machine("service URL", url, 2048).map_err(RequestError::Invalid)?;
        self.done(ControlMsg::ServiceSet {
            service,
            url: url.to_owned(),
        })
    }

    /// `ServiceClear` (9.5; `SERVICES`; admin).
    pub fn service_clear(&mut self, service: ServiceKind) -> Result<(), RequestError> {
        self.done(ControlMsg::ServiceClear { service })
    }

    /// `ServiceStatus` (9.5; `SERVICES`; admin).
    pub fn service_status(&mut self, service: ServiceKind) -> Result<ServiceStatus, RequestError> {
        let r = self.request6(ControlMsg::ServiceStatus { service })?;
        self.answer(r, answer::service_status)
    }

    /// `GrantDeposit` (9.6; `SERVICES`; admin, any path).
    pub fn grant_deposit(&mut self, service: ServiceKind, grant: &str) -> Result<(), RequestError> {
        machine("grant", grant, 2048).map_err(RequestError::Invalid)?;
        self.done(ControlMsg::GrantDeposit {
            service,
            grant: grant.to_owned(),
        })
    }

    /// `GrantNeeds` (9.6; `SERVICES`; admin).
    pub fn grant_needs(&mut self) -> Result<GrantNeeds, RequestError> {
        let r = self.request6(ControlMsg::GrantNeeds)?;
        self.answer(r, answer::grant_needs)
    }

    /// `SyncStatus` (11; `SYNC`; admin).
    pub fn sync_status(&mut self) -> Result<SyncStatusInfo, RequestError> {
        let r = self.request6(ControlMsg::SyncStatus)?;
        self.answer(r, answer::sync_status)
    }

    /// `JoinFetch` (11.3; `SYNC`; the device that paired with that
    /// invitation, on the same connection).
    pub fn join_fetch(&mut self, inv_id: [u8; 16]) -> Result<SecretBytes, RequestError> {
        let r = self.request6(ControlMsg::JoinFetch { inv_id })?;
        self.answer(r, answer::join_wrap)
    }

    /// `ManagedApply` (12; `SYNC`; admin): at most
    /// [`MANAGED_DOC_MAX`] bytes; an empty document removes the rules.
    /// Returns the channel secrets the host is missing; the daemon's
    /// diagnostics come back as `Daemon{Invalid, message}`.
    pub fn managed_apply(&mut self, doc: &str) -> Result<Vec<String>, RequestError> {
        if doc.len() > MANAGED_DOC_MAX {
            return Err(RequestError::Invalid(ProtoError::TooLarge {
                what: "managed rules",
                limit: MANAGED_DOC_MAX as u64,
            }));
        }
        let r = self.request6(ControlMsg::ManagedApply {
            doc: doc.to_owned(),
        })?;
        self.answer(r, answer::managed_applied)
    }

    /// `PairVia` (6.4, 7.3, 7.6, 13.2; `DEVICES`; a local peer only, decided
    /// at J2): the local daemon pairs this desktop with the daemon the
    /// target names. The short form without `expect_key_id` answers
    /// [`PairedVia::Check`] (nothing sent to the daemon yet); the caller
    /// shows the fingerprint, and on the user's confirmation asks again
    /// with it. Never returns a secret.
    pub fn pair_via(
        &mut self,
        target: &PairTarget,
        name: &str,
        platform: Platform,
        expect_key_id: Option<[u8; 16]>,
    ) -> Result<PairedVia, RequestError> {
        let name = cap_text("device name", name, text::NAME_MAX)?;
        let target = match target {
            PairTarget::Uri(u) => {
                let u = u.expose().trim();
                machine("pairing URI", u, 1024).map_err(RequestError::Invalid)?;
                hermitty_session_proto::msg::PairTarget::Uri { uri: u.to_owned() }
            }
            PairTarget::ShortCode { endpoint, code } => {
                let (e, c) = (endpoint.trim(), code.expose().trim());
                machine("endpoint", e, 255).map_err(RequestError::Invalid)?;
                machine("short code", c, 64).map_err(RequestError::Invalid)?;
                hermitty_session_proto::msg::PairTarget::ShortCode {
                    endpoint: e.to_owned(),
                    short_code: c.to_owned(),
                }
            }
        };
        let r = self.request6(ControlMsg::PairVia {
            target,
            name,
            platform,
            expect_key_id,
        })?;
        self.answer(r, |m| answer::paired_via(m, expect_key_id))
    }

    /// `RotateDaemonKey` (7.7; `DEVICES`; an admin on a local or SSH peer
    /// only; J2).
    pub fn rotate_daemon_key(
        &mut self,
        step: hermitty_session_proto::msg::RotationStep,
    ) -> Result<DaemonKeyRotation, RequestError> {
        let r = self.request6(ControlMsg::RotateDaemonKey { step })?;
        self.answer(r, answer::daemon_key_rotation)
    }

    /// `SyncNow` (11.5; `SYNC`; admin; J2).
    pub fn sync_now(&mut self) -> Result<(), RequestError> {
        self.done(ControlMsg::SyncNow)
    }

    /// `SyncRotate` (11.1, 11.3; `SYNC`; an admin on a local or SSH peer
    /// only; J2).
    pub fn sync_rotate(&mut self) -> Result<(), RequestError> {
        self.done(ControlMsg::SyncRotate)
    }

    /// `SyncRecovery` (11.3; `SYNC`; an admin on a local or SSH peer only;
    /// J2): the recovery code, a secret (show it once; never log it).
    pub fn sync_recovery(&mut self) -> Result<SecretText, RequestError> {
        let r = self.request6(ControlMsg::SyncRecovery)?;
        self.answer(r, answer::recovery_code)
    }

    /// `SyncInvite` (11.3; `SYNC`; an admin on a local or SSH peer only;
    /// J3): the re-join URI, a secret (show it once; never log it).
    pub fn sync_invite(&mut self) -> Result<SecretText, RequestError> {
        let r = self.request6(ControlMsg::SyncInvite)?;
        self.answer(r, answer::sync_invite_uri)
    }

    /// `SyncJoin` (11.3; `SYNC`; an admin on a local or SSH peer only;
    /// J3): adopts the sync key a re-join URI opens.
    pub fn sync_join(&mut self, uri: &SecretText) -> Result<(), RequestError> {
        self.done(ControlMsg::SyncJoin {
            uri: uri.expose().to_owned(),
        })
    }

    /// `RotateRoute` (8.3, 8.5; `DEVICES`; an admin on a local or SSH peer
    /// only; J3): a new broker routing id.
    pub fn rotate_route(&mut self) -> Result<(), RequestError> {
        self.done(ControlMsg::RotateRoute)
    }

    /// `KnownDaemons` (6.5, 15; `DEVICES`; a local peer only): the daemons
    /// this desktop paired with, from its local daemon's file.
    pub fn known_daemons(&mut self) -> Result<Vec<KnownDaemon>, RequestError> {
        let r = self.request6(ControlMsg::KnownDaemons)?;
        self.answer(r, answer::known_daemons)
    }

    /// `RotateOwnKey` (7.7; `DEVICES`; a local peer only): `devices
    /// rotate-key`. The local daemon dials every known daemon, so this
    /// can take a while (each unreachable one costs up to its dial limit).
    pub fn rotate_own_key(&mut self, finish: bool) -> Result<OwnKeyRotation, RequestError> {
        self.gate6(&ControlMsg::RotateOwnKey { finish })?;
        let expect = crate::reply_of(&ControlMsg::RotateOwnKey { finish }).ok_or(
            RequestError::Invalid(ProtoError::Malformed("not a request with one reply")),
        )?;
        // Up to 256 daemons, each dialled with its own step limit.
        let deadline = Instant::now() + OWN_KEY_ROTATION_WAIT;
        let r = self.exchange(ControlMsg::RotateOwnKey { finish }, expect, deadline)?;
        self.answer(r, answer::own_key_rotation)
    }

    /// `BrokerLinkStatus` (8.6, 9.4; `SERVICES`; admin): the broker link's
    /// state, named limits and last refusal.
    pub fn broker_link_status(&mut self) -> Result<BrokerLinkStatus, RequestError> {
        let r = self.request6(ControlMsg::BrokerLinkStatus)?;
        self.answer(r, answer::broker_link_status)
    }

    /// `JoinMint` (7.5, 11.3; `SYNC`; a local peer only): a join secret
    /// and wrap of this desktop's sync key bound to another host's
    /// invitation (`pair -H HOST --join`).
    pub fn join_mint(&mut self, inv_id: [u8; 16]) -> Result<JoinMaterial, RequestError> {
        let r = self.request6(ControlMsg::JoinMint { inv_id })?;
        self.answer(r, answer::join_minted)
    }

    /// The daemon's unprompted Phase 6 messages received while this
    /// connection waited for replies (at most 16 kept, oldest dropped).
    pub fn take_notices(&mut self) -> Vec<DaemonNotice> {
        std::mem::take(&mut self.notices)
    }

    // ------------------------------------------------------------ plumbing

    /// The local refusals of a Phase 6 kind: unpaired, feature not
    /// granted, caps. Nothing is sent.
    fn gate6(&self, c: &ControlMsg) -> Result<(), RequestError> {
        let f = Feature::of(c).ok_or(RequestError::Invalid(ProtoError::Malformed(
            "not a Phase 6 request",
        )))?;
        if self.unpaired && !matches!(c, ControlMsg::PairRequest { .. }) {
            return Err(RequestError::Unpaired);
        }
        if self.server.features & f.bit() == 0 {
            return Err(RequestError::Unsupported(f));
        }
        precheck(c, self.wire.decoder.limits(), self.server.max_frame)
            .map_err(RequestError::Invalid)
    }

    /// Sends a Phase 6 request and waits for its reply (an `Error` reply
    /// is [`ClientError::Daemon`]).
    fn request6(&mut self, c: ControlMsg) -> Result<ControlMsg, RequestError> {
        self.gate6(&c)?;
        let expect = crate::reply_of(&c).ok_or(RequestError::Invalid(ProtoError::Malformed(
            "not a request with one reply",
        )))?;
        let deadline = Instant::now() + self.opts.timing.request;
        Ok(self.exchange(c, expect, deadline)?)
    }

    /// A request answered with `Done`.
    fn done(&mut self, c: ControlMsg) -> Result<(), RequestError> {
        let r = self.request6(c)?;
        self.answer(r, |m| answer::done(&m))
    }

    /// Validates a reply; a violation closes the connection.
    fn answer<T>(
        &mut self,
        m: ControlMsg,
        v: impl FnOnce(ControlMsg) -> Result<T, ProtoError>,
    ) -> Result<T, RequestError> {
        v(m).map_err(|e| {
            self.wire.violation(&e);
            RequestError::Answer(e)
        })
    }
}

/// A caller's text: refused over `max`, else sanitised.
fn cap_text(what: &'static str, s: &str, max: usize) -> Result<String, RequestError> {
    if s.len() > max {
        return Err(RequestError::Invalid(ProtoError::TooLarge {
            what,
            limit: max as u64,
        }));
    }
    Ok(text::sanitize(s, max))
}

/// What the writer would refuse (and drop) for `c`: the codec's field caps
/// and the whole message's size cap.
pub(crate) fn precheck(
    c: &ControlMsg,
    l: &hermitty_session_proto::Limits,
    max_frame: u32,
) -> Result<(), ProtoError> {
    let m = Message::Control(c.clone());
    check_message(&m, l)?;
    let mut enc = Encoder::new(max_frame, false);
    let mut sink = Vec::new();
    enc.encode(&m, &mut sink)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_matches_the_j1_vector() {
        let id: [u8; 16] = core::array::from_fn(|i| i as u8);
        let f = fingerprint(&id);
        assert_eq!(f, "SHA256:AAECAwQFBgcICQoLDA0ODw");
        assert_eq!(f.len(), 29);
    }

    #[test]
    fn fingerprint_uses_the_standard_alphabet() {
        assert_eq!(
            fingerprint(&[0xff; 16]),
            format!("SHA256:{}/w", "/".repeat(20))
        );
        assert_eq!(fingerprint(&[0xfb; 16]), "SHA256:+/v7+/v7+/v7+/v7+/v7+w");
    }

    #[test]
    fn key_ids_are_the_first_16_bytes_of_sha256() {
        // SHA-256("abc") = ba7816bf 8f01cfea 414140de 5dae2223 …
        assert_eq!(
            key_id(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23
            ]
        );
    }

    #[test]
    fn secrets_are_redacted_in_debug() {
        let a = PairArgs {
            inv_id: [7; 16],
            name: "phone".into(),
            platform: Platform::Linux,
            install_id: [1; 16],
            proof: Secret([0xAB; 32]),
        };
        let d = format!("{a:?}");
        assert!(
            !d.contains("171") && !d.contains("AB") && !d.contains("ab"),
            "{d}"
        );
        let t = format!("{:?}", SecretText("pair:v1?s=SECRET".into()));
        assert!(!t.contains("SECRET"), "{t}");
        let w = format!("{:?}", SecretBytes(vec![0x5A; 40]));
        assert!(!w.contains("90"), "{w}");
    }

    #[test]
    fn the_feature_of_each_phase6_kind() {
        assert_eq!(Feature::of(&ControlMsg::DaemonInfo), Some(Feature::Devices));
        assert_eq!(
            Feature::of(&ControlMsg::GrantNeeds),
            Some(Feature::Services)
        );
        assert_eq!(Feature::of(&ControlMsg::SyncStatus), Some(Feature::Sync));
        assert_eq!(Feature::of(&ControlMsg::ListProfiles), None);
        assert!(Feature::Sync.not_granted().contains("SYNC"));
    }
}
