//! The `push` channel kind (supporter-services spec 10.3): seals each
//! delivery with `K_push` for every paired device with an enabled push
//! target and sends it through the relay this daemon is enrolled with. It
//! implements `crate::msg::PushPort`.
//!
//! Owner: WP-SERVICES (wave 3).
//!
//! # What a push carries
//! `{"v":1,"id":<event ULID>,"kind":<event type>,"session":<name>,
//! "title":<pane title>,"at":<ms>}` sealed with ChaCha20-Poly1305 under
//! `K_push = HKDF(K_notify(epoch), "push key v1")` with the `push_id` in
//! the AAD (`crabitty_relay_client::seal_push`); never command or output
//! text (ADR 0113 7.1): the event's `data` (where `command`, excerpts and
//! bodies live) is never read here. The collapse id is
//! `HMAC(K_collapse, session id)[0..16]` (`collapse_id`), so the relay and
//! the provider learn nothing of the session.
//!
//! # Relay requests
//! Every request is signed by the daemon key, and a relay allows one
//! request in flight per key: the daemon's [`RelayLink`] sends them from
//! the relay agent's thread (the integration owner's implementation for
//! `relay::RelayService`). `410 gone` drops the device's target; `503
//! unavailable` keeps it (retryable delivery); `402 lapsed` presents the
//! stored relay grant again ([`PushOptions::renew`]) and retries once.
//! A retried delivery may reach a device twice; the device drops repeated
//! event ids (10.3).
//!
//! # No device to push to
//! `push` is a built-in channel, so a rule may name it before any device
//! is paired: an ordinary delivery with no enabled target is done at once
//! (nothing to send, nothing to retry), and `notify test push`
//! ([`crate::events::NOTIFY_TEST_RULE`]) fails with [`NO_PUSH_DEVICE`] so
//! the person learns the test went nowhere.

#[cfg(all(test, unix))]
mod tests;

use std::sync::Arc;

use crabitty_crypto::{KeyId, KeyStore, PublicKey};
use crabitty_notify::{Delivery, DeliveryError};
use crabitty_relay_client::{
    ErrorCode, PushOutcome, PushPayload, RelayError, collapse_id, k_push, seal_push,
};

use crate::msg::PushPort;
use crate::services::DeviceDirectory;

/// A watch granted to a paired device (10.2): what `WatchPairedGranted`
/// carries besides the epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedWatch {
    /// The watch's handle.
    pub handle: [u8; 16],
    /// The relay (its origin).
    pub relay_url: String,
    /// The host id (16 hex digits).
    pub host_id: String,
    /// The heartbeat deadline (s).
    pub deadline_s: u32,
}

/// The daemon's relay as the service agent and the push channel use it.
/// The daemon's implementation sends every request from the relay agent's
/// thread, so the daemon key has one request in flight (10.3, J2).
pub trait RelayLink: Send + Sync {
    /// The relay this daemon is enrolled with (its URL as recorded), if
    /// any.
    fn enrolled(&self) -> Option<String>;
    /// `POST /v1/push/{push_id}/send` in the daemon role (10.3).
    ///
    /// # Errors
    /// Not enrolled, the exchange, or the relay's refusal.
    fn send_push(
        &self,
        push_id: &[u8; 16],
        sealed: &[u8],
        collapse: Option<&[u8; 16]>,
    ) -> Result<PushOutcome, RelayError>;
    /// Presents a fresh relay grant (10.1): `PUT /v1/daemon/grant` when
    /// enrolled, else enrolment with the grant at the configured relay.
    ///
    /// # Errors
    /// No relay configured, the exchange, or the relay's refusal.
    fn present_grant(&self, grant: &str) -> Result<(), RelayError>;
    /// A watch on this daemon for a paired device, sealed with the
    /// device's `K_notify` (10.2: no key travels; both ends derived it).
    /// Asking again for the same device replaces the watch under the same
    /// handle (a new epoch re-seals it). With `push` the relay also pushes
    /// each fired notice to the device's push registrations (10.4); the
    /// flag is kept with the watch, so a re-seal keeps it.
    ///
    /// # Errors
    /// Not enrolled, the watch limit, the key store or the relay.
    fn watch_paired(
        &self,
        device: &PublicKey,
        label: &str,
        k_notify: &[u8; 32],
        push: bool,
    ) -> Result<PairedWatch, String>;
}

/// The key-store name of a device's `K_notify` for an epoch (4.1).
fn notify_name(id: &KeyId, epoch: u32) -> String {
    format!("pair-{}-{epoch}", id.hex())
}

/// Reads a device's `K_notify(epoch)` from the key store.
pub(crate) fn load_k_notify(
    store: &dyn KeyStore,
    id: &KeyId,
    epoch: u32,
) -> Result<crabitty_crypto::zeroize::Zeroizing<[u8; 32]>, String> {
    let v = store
        .get(&crate::relay::watch_key_service(), &notify_name(id, epoch))
        .map_err(|e| format!("the key store: {e}"))?
        .ok_or("no notify key is stored for this device")?;
    let v = crabitty_crypto::zeroize::Zeroizing::new(v);
    let k: [u8; 32] = v
        .as_slice()
        .try_into()
        .map_err(|_| "the stored notify key is not 32 bytes")?;
    Ok(crabitty_crypto::zeroize::Zeroizing::new(k))
}

/// Relay URLs compared as the actor compares a `PushTarget`'s (10.3):
/// scheme and host case, the default port and a trailing `/` do not
/// count, the path does. A URL with a credential, a query or a fragment
/// matches nothing. (The address policy is the relay agent's; this only
/// tells relays apart.)
#[must_use]
pub fn same_relay(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> Option<String> {
        let (scheme, rest) = s.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https")
            || rest.is_empty()
            || rest.contains(['@', '?', '#'])
            || !rest.bytes().all(|b| b.is_ascii_graphic())
        {
            return None;
        }
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let mut authority = authority.to_ascii_lowercase();
        let default = if scheme == "https" { ":443" } else { ":80" };
        if authority.ends_with(default) {
            authority.truncate(authority.len() - default.len());
        }
        if authority.is_empty() {
            return None;
        }
        Some(format!(
            "{scheme}://{authority}{}",
            path.trim_end_matches('/')
        ))
    }
    matches!((norm(a), norm(b)), (Some(x), Some(y)) if x == y)
}

/// The push payload of a delivery (10.3): the event's id, type, time,
/// session name and pane title as the delivery may show them (sanitised);
/// never `data` (command text, excerpts, bodies).
///
/// # Errors
/// An event id that is not a ULID or a type over the caps.
pub fn payload_of(d: &Delivery) -> Result<PushPayload, RelayError> {
    let e = d.shown_event();
    let session = e.session.as_ref().map_or("", |s| s.name.as_str());
    let title = e.pane.as_ref().map_or("", |p| p.title.as_str());
    PushPayload::new(&e.id, &e.kind.as_type(), session, title, e.time_ms)
}

/// What the push channel needs.
#[derive(Clone)]
pub struct PushOptions {
    /// The key store (`K_notify`).
    pub key_store: Arc<dyn KeyStore>,
    /// The device registry (targets, epochs; `Gone` drops a target).
    pub devices: Arc<dyn DeviceDirectory>,
    /// The relay.
    pub relay: Arc<dyn RelayLink>,
    /// Presents the daemon's stored relay grant to the relay again after a
    /// `lapsed` answer (the service agent's
    /// [`crate::services::ServicesService::present_relay_grant`]); `true`
    /// when it was accepted.
    pub renew: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for PushOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushOptions")
            .field("renew", &self.renew.is_some())
            .finish_non_exhaustive()
    }
}

/// The `push` channel kind.
#[derive(Debug)]
pub struct PushService {
    o: PushOptions,
}

/// What `notify test push` says when no paired device has turned push
/// notifications on.
pub const NO_PUSH_DEVICE: &str = "No paired device has turned on push notifications, \
     so the test was not sent anywhere; pair a phone and turn on notifications in its app first.";

fn log(m: &str) {
    eprintln!("{}: push: {m}", crabitty_brand::SESSION_BINARY_NAME);
}

fn failed(retryable: bool, m: impl Into<String>) -> DeliveryError {
    DeliveryError {
        retryable,
        message: m.into(),
    }
}

/// What one target's send came to.
enum Sent {
    Delivered,
    Dropped,
    Retry(String),
    Failed(String),
}

impl PushService {
    /// The channel over these options.
    #[must_use]
    pub fn new(o: PushOptions) -> Self {
        Self { o }
    }

    fn send_one(
        &self,
        id: &KeyId,
        push_id: &[u8; 16],
        sealed: &[u8],
        collapse: Option<&[u8; 16]>,
    ) -> Sent {
        let mut renewed = false;
        loop {
            match self.o.relay.send_push(push_id, sealed, collapse) {
                Ok(PushOutcome::Accepted) => return Sent::Delivered,
                Ok(PushOutcome::Gone) => {
                    // 10.3: the provider says the token is dead; the device
                    // registers again (and sends a new `PushTarget`).
                    if let Err(e) = self.o.devices.set_push(id, None) {
                        log(&format!("cannot drop a gone push target: {e}"));
                    }
                    return Sent::Dropped;
                }
                Err(e) if e.code() == Some(ErrorCode::Lapsed) && !renewed => {
                    renewed = true;
                    let ok = self.o.renew.as_ref().is_some_and(|r| r());
                    if !ok {
                        return Sent::Retry(
                            "the relay grant lapsed and no fresh grant was accepted".into(),
                        );
                    }
                }
                Err(e @ RelayError::Relay { status: 503, .. })
                | Err(e @ (RelayError::Exchange(_) | RelayError::Busy)) => {
                    // 10.3 (J2): the provider asked to retry, or the relay is
                    // unreachable: keep the target, retry the delivery.
                    return Sent::Retry(e.to_string());
                }
                Err(e) if e.code() == Some(ErrorCode::Limited) => {
                    // A rate limit: this push is dropped, nothing queued.
                    return Sent::Failed(e.to_string());
                }
                Err(e) if e.code() == Some(ErrorCode::Lapsed) => {
                    return Sent::Retry(e.to_string());
                }
                Err(e) => return Sent::Failed(e.to_string()),
            }
        }
    }
}

impl PushPort for PushService {
    fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError> {
        let targets: Vec<_> = self
            .o
            .devices
            .devices()
            .into_iter()
            .filter(|e| e.notify_epoch > 0 && e.push.as_ref().is_some_and(|p| p.enabled))
            .collect();
        if targets.is_empty() {
            if d.rule == crate::events::NOTIFY_TEST_RULE {
                return Err(failed(false, NO_PUSH_DEVICE));
            }
            return Ok(());
        }
        let Some(enrolled) = self.o.relay.enrolled() else {
            return Err(failed(
                false,
                "this daemon is not enrolled with a relay, so it cannot send pushes",
            ));
        };
        let payload = payload_of(d).map_err(|e| failed(false, e.to_string()))?;
        let session = d.event.session.as_ref().map(|s| s.id.to_string());
        let mut retry: Option<String> = None;
        let mut fail: Option<String> = None;
        let mut delivered = 0usize;
        for t in &targets {
            let id = t.key_id();
            let Some(p) = &t.push else { continue };
            if !same_relay(&p.relay_url, &enrolled) {
                // The actor refuses such targets (10.3); one left from
                // before a re-enrolment cannot be served.
                log(&format!(
                    "device {}: its push target names another relay; skipped",
                    id.hex()
                ));
                continue;
            }
            // 10.2 as amended: the acknowledged epoch, else the previous.
            let k = match load_k_notify(&*self.o.key_store, &id, t.sealing_epoch()) {
                Ok(k) => k,
                Err(e) => {
                    log(&format!("device {}: {e}", id.hex()));
                    fail.get_or_insert(e);
                    continue;
                }
            };
            let kp = crabitty_crypto::zeroize::Zeroizing::new(k_push(&k));
            let sealed = match seal_push(&kp, &p.push_id, &payload) {
                Ok(s) => s,
                Err(e) => {
                    fail.get_or_insert(e.to_string());
                    continue;
                }
            };
            let collapse = session.as_deref().map(|s| collapse_id(&k, s));
            match self.send_one(&id, &p.push_id, &sealed, collapse.as_ref()) {
                Sent::Delivered => delivered += 1,
                Sent::Dropped => {}
                Sent::Retry(m) => {
                    log(&format!("device {}: {m}", id.hex()));
                    retry.get_or_insert(m);
                }
                Sent::Failed(m) => {
                    log(&format!("device {}: {m}", id.hex()));
                    fail.get_or_insert(m);
                }
            }
        }
        if let Some(m) = retry {
            return Err(failed(true, format!("push: {m}")));
        }
        match fail {
            Some(m) if delivered == 0 => Err(failed(false, format!("push: {m}"))),
            _ => Ok(()),
        }
    }
}
