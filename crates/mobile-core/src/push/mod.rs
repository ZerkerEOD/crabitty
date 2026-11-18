//! Push registration, relay grants, the push.json index, missed alerts and
//! the app-process push openers (MPUSH; mobile spec 8, 11.3). MPUSH also
//! owns `crates/mobile-push/**` bodies.
//!
//! Registration (8.2): the shell hands its token to [`push_register`];
//! the module keeps it (memory and key store: `<APP_ID>.push`
//! `registration`), and for each host with notifications on, at the next
//! connection to it ([`Signal::HostConnected`]) or at once when asked,
//! dials it on a control connection of its own, asks `WatchPaired { push:
//! true }` for the watch and its relay, registers at that relay (`GET
//! /v1/push/providers` first, `GET /v1/push/vapid` for `webpush`, the
//! device's relay grant when the relay is the configured one) and sends
//! `PushTarget` to the host. `push.json` records the registration per
//! relay, which hosts were told, and the hosts index the opener tries
//! keys from, kept in step with `daemons.json`. A token change deletes
//! every registration first; turning a host off sends `PushTarget {
//! enabled: false }` and deletes a registration no host uses any more.
//! Relay and grant refusals become fixed texts (8.2 step 6).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use hermitty_crypto::KeyId;
use hermitty_crypto::zeroize::Zeroizing;
use hermitty_mobile_push::open::state::{Current, RelayEntry};
use hermitty_mobile_push::open::{self as mp, webpush};
use hermitty_mobile_push::{NotificationContent, PushOpen};
use hermitty_relay_client::encoding::{b64_encode, hex_decode, hex_encode};
use hermitty_relay_client::{PushToken, RelayUrl, Sequencer};
use serde::{Deserialize, Serialize};

use crate::api::ctx::{Ctx, Signal};
use crate::api::platform::PushStoreAdapter;
use crate::api::rt::Completion;
use crate::api::{
    CoreError, HostAlert, PlatformKeyStore, PushProvider, PushRegistration, PushState,
    RelayPushInfo, WebPushKeys,
};

#[cfg(test)]
mod go_relay;
mod index;
mod link;
mod relay;
#[cfg(test)]
mod tests;

pub use link::{Backend, HostLink, LinkError};

// ----------------------------------------------------------- failure texts

/// The host refused the target: it uses another relay (8.2 step 4).
pub const FAIL_ANOTHER_RELAY: &str = "another_relay";
/// The relay does not offer the phone's push service.
pub const FAIL_PROVIDER: &str = "provider_unavailable";
/// The relay could not be reached.
pub const FAIL_RELAY_UNREACHABLE: &str = "relay_unreachable";
/// The relay refused the registration.
pub const FAIL_RELAY_REFUSED: &str = "relay_refused";
/// The relay asked to try later.
pub const FAIL_RELAY_BUSY: &str = "relay_busy";
/// The relay refused the token (its address policy or form).
pub const FAIL_BAD_TOKEN: &str = "bad_token";
/// The relay refused the request time.
pub const FAIL_CLOCK: &str = "clock";
/// The host refused push.
pub const FAIL_HOST_REFUSED: &str = "host_refused";

/// The fixed text of a failure code (8.2 step 6: never a service's own
/// words).
#[must_use]
pub fn failure_text(code: &str) -> &'static str {
    match code {
        FAIL_ANOTHER_RELAY => "push not set up: the host uses another relay",
        FAIL_PROVIDER => "push not set up: the relay does not offer this push service",
        FAIL_RELAY_UNREACHABLE => "push not set up: the relay could not be reached",
        FAIL_RELAY_BUSY => "push not set up: the relay is busy; it is tried again later",
        FAIL_BAD_TOKEN => "push not set up: the relay refused this phone's push address",
        FAIL_CLOCK => "push not set up: this phone's clock and the relay's differ",
        FAIL_HOST_REFUSED => "push not set up: the host refused it",
        _ => "push not set up: the relay refused the registration",
    }
}

// ------------------------------------------------------------------- state

/// The registration the shell gave (8.2 step 1), with the token in the
/// form the relay takes (the compact JSON of 8.4 for `webpush`).
#[derive(Clone)]
pub struct Registration {
    /// The provider.
    pub provider: PushProvider,
    /// The token as registered.
    pub token: Zeroizing<String>,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration")
            .field("provider", &self.provider.wire())
            .field("token_len", &self.token.len())
            .finish()
    }
}

impl Registration {
    fn sha256_hex(&self) -> String {
        hex_encode(&hermitty_crypto::sha256(self.token.as_bytes()))
    }

    fn current(&self) -> Current {
        Current {
            provider: self.provider.wire().to_owned(),
            token_sha256: self.sha256_hex(),
        }
    }
}

/// The module's state in [`Ctx`] (MPUSH's own type).
#[derive(Default)]
pub struct State {
    file: Arc<Mutex<()>>,
    reg: Mutex<Option<Option<Registration>>>,
    busy: Mutex<HashSet<String>>,
    keys: Mutex<()>,
    /// Registering, withdrawing and following the setting, one at a time.
    order: Mutex<()>,
    seqs: OnceLock<Arc<Sequencer>>,
    backend: Mutex<Option<Arc<dyn Backend>>>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("push::State").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    /// The process's one `push.json` writer lock.
    pub(crate) fn file_lock(&self) -> MutexGuard<'_, ()> {
        lock(&self.file)
    }

    /// The device key's sequencer (seq kept in `push.json`).
    pub(crate) fn sequencer(&self, ctx: &Ctx) -> Arc<Sequencer> {
        Arc::clone(self.seqs.get_or_init(|| {
            Arc::new(Sequencer::new(Box::new(index::FileSeq {
                dir: index::state_dir(ctx),
                lock: Arc::clone(&self.file),
            })))
        }))
    }

    pub(crate) fn backend(&self) -> Option<Arc<dyn Backend>> {
        lock(&self.backend).clone()
    }
}

/// Replaces the network backend (tests; the module is private, so the
/// `testing` feature cannot reach it from outside).
#[cfg(test)]
pub fn set_backend(ctx: &Arc<Ctx>, b: Arc<dyn Backend>) {
    *lock(&ctx.push.backend) = Some(b);
}

// ------------------------------------------------------- the registration

const REGISTRATION: &str = "registration";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRegistration {
    provider: String,
    token: String,
}

fn provider_of(s: &str) -> Option<PushProvider> {
    [
        PushProvider::Apns,
        PushProvider::Fcm,
        PushProvider::WebPush,
        PushProvider::UnifiedPush,
        PushProvider::Fake,
    ]
    .into_iter()
    .find(|p| p.wire() == s)
}

/// The registration held (memory, else the key store).
fn registration(ctx: &Ctx) -> Option<Registration> {
    let mut g = lock(&ctx.push.reg);
    if let Some(r) = g.as_ref() {
        return r.clone();
    }
    let loaded = (|| {
        let v = Zeroizing::new(ctx.keys.get(&mp::push_service(), REGISTRATION).ok()??);
        let s: StoredRegistration = serde_json::from_slice(&v).ok()?;
        let token = Zeroizing::new(s.token);
        Some(Registration {
            provider: provider_of(&s.provider)?,
            token,
        })
    })();
    *g = Some(loaded.clone());
    loaded
}

fn keep_registration(ctx: &Ctx, r: Option<&Registration>) -> Result<(), CoreError> {
    match r {
        Some(r) => {
            let v = Zeroizing::new(
                serde_json::to_vec(&StoredRegistration {
                    provider: r.provider.wire().to_owned(),
                    token: r.token.to_string(),
                })
                .map_err(|_| CoreError::internal("registration encoding"))?,
            );
            ctx.keys
                .put(&mp::push_service(), REGISTRATION, &v)
                .map_err(|e| CoreError::platform(e.to_string()))?;
        }
        None => {
            ctx.keys
                .delete(&mp::push_service(), REGISTRATION)
                .map_err(|e| CoreError::platform(e.to_string()))?;
        }
    }
    *lock(&ctx.push.reg) = Some(r.cloned());
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebPushToken {
    endpoint: String,
    p256dh: String,
    auth: String,
}

/// The token in the relay's form: for `webpush` the compact JSON
/// `{"endpoint","p256dh","auth"}` with this phone's keys (8.4), from the
/// endpoint alone or from a JSON token whose keys must be ours.
fn wire_token(ctx: &Ctx, r: &PushRegistration) -> Result<Zeroizing<String>, CoreError> {
    let invalid = |m: &str| CoreError::Invalid { detail: m.into() };
    let token = match r.provider {
        PushProvider::WebPush => {
            let keys = webpush_keys_inner(ctx)?;
            let endpoint = if r.token.starts_with('{') {
                let t: WebPushToken = serde_json::from_str(&r.token)
                    .map_err(|_| invalid("the Web Push registration is not valid JSON"))?;
                if t.p256dh != keys.p256dh || t.auth != keys.auth {
                    return Err(invalid(
                        "the Web Push registration carries keys this phone did not make",
                    ));
                }
                t.endpoint
            } else {
                r.token.clone()
            };
            if !endpoint.starts_with("https://")
                || endpoint.len() > 2048
                || !endpoint.bytes().all(|c| c.is_ascii_graphic())
            {
                return Err(invalid("the push endpoint must be an https URL"));
            }
            serde_json::to_string(&WebPushToken {
                endpoint,
                p256dh: keys.p256dh,
                auth: keys.auth,
            })
            .map_err(|_| invalid("push endpoint"))?
        }
        _ => r.token.clone(),
    };
    let t = PushToken::parse(&token).map_err(|e| invalid(&e.to_string()))?;
    Ok(Zeroizing::new(t.as_str().to_owned()))
}

// ------------------------------------------------------------- per host

fn alert(ctx: &Ctx, host: &str, code: &str) {
    ctx.events.on_host_alert(
        host.to_owned(),
        HostAlert::PushFailed {
            reason: failure_text(code).to_owned(),
        },
    );
}

fn set_failure(ctx: &Ctx, host: &str, code: Option<&str>) {
    let _ = index::update(ctx, |f| {
        if let Some(h) = f.host_mut(host) {
            h.failure = code.map(str::to_owned);
        }
    });
    if let Some(c) = code {
        alert(ctx, host, c);
    }
    ctx.events.on_hosts_changed();
}

/// Makes sure `reg` is registered at `relay`: the `push_id` recorded for
/// the same token, else a new registration (providers checked first).
fn ensure_relay(
    ctx: &Arc<Ctx>,
    relay: &RelayUrl,
    reg: &Registration,
) -> Result<[u8; 16], &'static str> {
    let sha = reg.sha256_hex();
    let held = index::load(ctx)
        .ok()
        .and_then(|f| f.relay(relay.origin()).cloned());
    if let Some(r) = &held
        && r.token_sha256 == sha
        && r.provider == reg.provider.wire()
        && let Some(id) = hex_decode::<16>(&r.push_id)
    {
        return Ok(id);
    }
    let ex = link::backend(ctx).exchange(ctx, relay);
    let grant = relay::device_grant(ctx, relay);
    // An older registration of another token at this relay goes first.
    if let Some(old) = held.and_then(|r| hex_decode::<16>(&r.push_id)) {
        let _ = relay::delete(ctx, &*ex, relay, &old, grant.as_deref().map(|g| g.as_str()));
    }
    match relay::providers(&*ex, relay) {
        Ok(Some(p)) if !p.iter().any(|n| n == reg.provider.wire()) => return Err(FAIL_PROVIDER),
        Ok(_) => {}
        Err(e) => return Err(relay::failure_code(&e)),
    }
    let vapid = if reg.provider == PushProvider::WebPush {
        relay::vapid(&*ex, relay).ok().flatten()
    } else {
        None
    };
    let id = relay::register(ctx, &*ex, relay, reg, grant.as_deref().map(|g| g.as_str()))
        .map_err(|e| relay::failure_code(&e))?;
    let entry = RelayEntry {
        url: relay.origin().to_owned(),
        push_id: hex_encode(&id),
        provider: reg.provider.wire().to_owned(),
        token_sha256: sha,
        told: Vec::new(),
        vapid,
        inbox_after: 0,
    };
    let saved = index::update(ctx, |f| {
        f.relays.retain(|r| r.url != entry.url);
        if f.relays.len() >= hermitty_mobile_push::open::state::MAX_RELAYS {
            return false;
        }
        f.relays.push(entry);
        true
    });
    match saved {
        Ok(true) => Ok(id),
        _ => Err(FAIL_RELAY_REFUSED),
    }
}

/// Registration steps 2 to 4 for one host (8.2). Unreachable hosts stay
/// pending (tried again at the next connection); failures are recorded
/// and raised as `PushFailed`.
fn set_up_host(ctx: &Arc<Ctx>, host: &str) {
    // 8.2: nothing is registered while push is off.
    if !crate::hosts::push_enabled(ctx) {
        return;
    }
    let Some(reg) = registration(ctx) else { return };
    let Ok(file) = index::load(ctx) else { return };
    let Some(entry) = file.host(host) else { return };
    if !entry.push {
        return;
    }
    let Some(id) = hex_decode::<16>(host) else {
        return;
    };
    {
        let mut busy = lock(&ctx.push.busy);
        if !busy.insert(host.to_owned()) {
            return;
        }
    }
    let result = set_up_host_inner(ctx, host, &KeyId(id), &reg);
    lock(&ctx.push.busy).remove(host);
    match result {
        Ok(()) => set_failure(ctx, host, None),
        Err(None) => {}
        Err(Some(code)) => set_failure(ctx, host, Some(code)),
    }
}

fn set_up_host_inner(
    ctx: &Arc<Ctx>,
    host: &str,
    id: &KeyId,
    reg: &Registration,
) -> Result<(), Option<&'static str>> {
    let backend = link::backend(ctx);
    let mut conn = backend.link(ctx, id).map_err(|e| link_code(&e))?;
    let watch = conn.watch_paired(true).map_err(|e| link_code(&e))?;
    let relay = RelayUrl::parse(&watch.relay_url).map_err(|_| Some(FAIL_RELAY_REFUSED))?;
    let origin = relay.origin().to_owned();
    let _ = index::update(ctx, |f| {
        if let Some(h) = f.host_mut(host) {
            h.relay = Some(origin.clone());
            h.watch = Some(hex_encode(&watch.handle));
            h.epoch = h.epoch.max(watch.epoch);
        }
    });
    let push_id = ensure_relay(ctx, &relay, reg).map_err(Some)?;
    conn.push_target(push_id, &watch.relay_url, true)
        .map_err(|e| link_code(&e))?;
    index::update(ctx, |f| {
        if let Some(r) = f.relay_mut(&origin)
            && !r.told.iter().any(|h| h == host)
        {
            r.told.push(host.to_owned());
        }
    })
    .map_err(|_| None)?;
    Ok(())
}

fn link_code(e: &LinkError) -> Option<&'static str> {
    match e {
        LinkError::Unreachable(_) => None,
        LinkError::AnotherRelay => Some(FAIL_ANOTHER_RELAY),
        LinkError::Refused(_) => Some(FAIL_HOST_REFUSED),
    }
}

/// Tells `host` to stop pushing and drops it from its relay's told list;
/// a registration no host uses any more is deleted (8.2 step 5).
fn tear_down_host(ctx: &Arc<Ctx>, host: &str) {
    let Ok(file) = index::load(ctx) else { return };
    let Some(r) = file
        .relays
        .iter()
        .find(|r| r.told.iter().any(|h| h == host))
    else {
        return;
    };
    let (Some(push_id), Some(id)) = (hex_decode::<16>(&r.push_id), hex_decode::<16>(host)) else {
        return;
    };
    let origin = r.url.clone();
    if let Ok(mut conn) = link::backend(ctx).link(ctx, &KeyId(id)) {
        let _ = conn.push_target(push_id, &origin, false);
    }
    let unused = index::update(ctx, |f| {
        let Some(r) = f.relay_mut(&origin) else {
            return false;
        };
        r.told.retain(|h| h != host);
        r.told.is_empty()
    })
    .unwrap_or(false);
    if unused {
        delete_relay(ctx, &origin);
    }
}

/// Deletes the registration at `origin` (best effort) and forgets it.
fn delete_relay(ctx: &Arc<Ctx>, origin: &str) {
    let Ok(file) = index::load(ctx) else { return };
    if let (Some(r), Ok(relay)) = (file.relay(origin), RelayUrl::parse(origin))
        && let Some(id) = hex_decode::<16>(&r.push_id)
    {
        let ex = link::backend(ctx).exchange(ctx, &relay);
        let grant = relay::device_grant(ctx, &relay);
        let _ = relay::delete(ctx, &*ex, &relay, &id, grant.as_deref().map(|g| g.as_str()));
    }
    let _ = index::update(ctx, |f| f.relays.retain(|r| r.url != origin));
}

fn hosts_wanting_push(ctx: &Ctx) -> Vec<String> {
    index::load(ctx)
        .map(|f| {
            f.hosts
                .iter()
                .filter(|h| h.push)
                .map(|h| h.id.clone())
                .collect()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------- the API

/// Every [`Signal`] (`HostPaired`, `HostForgotten`, `NotifyEpoch`,
/// `HostConnected`: registration steps 2 to 4 of 8.2 and push.json).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let c = Arc::clone(ctx);
    match s.clone() {
        Signal::HostPaired { .. } | Signal::HostForgotten { .. } | Signal::Foreground => {
            let _ = ctx.pool.spawn(move || {
                let _ = index::sync_hosts(&c);
            });
        }
        Signal::NotifyEpoch { host, epoch } => {
            let _ = ctx.pool.spawn(move || {
                let _ = index::update(&c, |f| {
                    if let Some(h) = f.host_mut(&host) {
                        h.epoch = h.epoch.max(epoch);
                    }
                });
            });
        }
        Signal::HostConnected { host } => {
            let _ = ctx.pool.spawn(move || {
                let _ = index::sync_hosts(&c);
                let told = index::load(&c).is_ok_and(|f| {
                    let relay = f.host(&host).and_then(|h| h.relay.clone());
                    f.relays
                        .iter()
                        .any(|r| Some(&r.url) == relay.as_ref() && r.told.contains(&host))
                });
                if !told {
                    set_up_host(&c, &host);
                }
            });
        }
        // 8.2: registration follows `Settings.push_enabled`.
        Signal::SettingsChanged => {
            let _ = ctx.pool.spawn(move || {
                let _ = follow_setting(&c);
            });
        }
        // Broadcast by `forget_everything` on a pool thread while the device
        // key still exists (6.4): every relay registration is deleted now,
        // signed with that key (best effort, each request under its own
        // timeout), before the key goes.
        Signal::EverythingForgotten => {
            if let Ok(f) = index::load(ctx) {
                for r in &f.relays {
                    delete_relay(ctx, &r.url);
                }
            }
            *lock(&ctx.push.reg) = Some(None);
        }
        // Synchronous, so the connection's `HostConnected` that follows
        // finds the host under its new id (its watch, relay and failure
        // kept; `K_notify` was moved by the device agent).
        Signal::HostRekeyed { old, new } => {
            let _ = index::update(ctx, |f| index::rekey(f, &old, &new));
        }
        Signal::Background
        | Signal::NetworkChanged(_)
        | Signal::MemoryWarning
        | Signal::Shutdown
        | Signal::ViewChanged { .. }
        | Signal::KeyChanged { .. }
        | Signal::HostRevoked { .. } => {}
    }
}

/// Registration follows `Settings.push_enabled` (8.2): turned on with a
/// token kept, the token is registered and every host wanting push is set
/// up; turned off, every host is told to stop and every relay
/// registration is deleted (the token stays kept for the next time).
fn follow_setting(ctx: &Arc<Ctx>) -> Result<(), CoreError> {
    let _order = lock(&ctx.push.order);
    let registered = index::load(ctx)?.current.is_some();
    if crate::hosts::push_enabled(ctx) {
        if !registered && let Some(reg) = registration(ctx) {
            register_with(ctx, &reg)?;
        }
    } else if registered {
        withdraw(ctx)?;
        ctx.events.on_hosts_changed();
    }
    Ok(())
}

/// Registration steps 1 to 5 of 8.2 for `reg` (push enabled).
fn register_with(c: &Arc<Ctx>, reg: &Registration) -> Result<(), CoreError> {
    index::sync_hosts(c)?;
    let current = reg.current();
    let changed = index::load(c)?.current.as_ref() != Some(&current);
    if changed {
        // A token change deletes every registration (8.2 step 5).
        let relays: Vec<String> = index::load(c)?
            .relays
            .iter()
            .map(|r| r.url.clone())
            .collect();
        for r in relays {
            delete_relay(c, &r);
        }
    }
    keep_registration(c, Some(reg))?;
    index::update(c, |f| {
        f.current = Some(current);
        for h in &mut f.hosts {
            h.failure = None;
        }
    })?;
    for host in hosts_wanting_push(c) {
        set_up_host(c, &host);
    }
    c.events.on_hosts_changed();
    Ok(())
}

/// Tells every host to stop and deletes every relay registration; the
/// token kept in the key store is left alone.
fn withdraw(c: &Arc<Ctx>) -> Result<(), CoreError> {
    let file = index::load(c)?;
    for r in &file.relays {
        for host in &r.told {
            tear_down_host(c, host);
        }
    }
    for r in index::load(c)?.relays {
        delete_relay(c, &r.url);
    }
    index::update(c, |f| {
        f.current = None;
        f.relays.clear();
        for h in &mut f.hosts {
            h.failure = None;
        }
    })?;
    Ok(())
}

/// See `MobileCore::push_register`.
pub fn push_register(ctx: &Arc<Ctx>, registration: PushRegistration) -> Completion<()> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let token = wire_token(&c, &registration)?;
        let reg = Registration {
            provider: registration.provider,
            token,
        };
        let _order = lock(&c.push.order);
        if !crate::hosts::push_enabled(&c) {
            // 8.2: push is off: the token is kept for when it is turned on
            // and nothing reaches a relay or a host; a registration made
            // while it was on is withdrawn.
            index::sync_hosts(&c)?;
            if index::load(&c)?.current.is_some() {
                withdraw(&c)?;
            }
            keep_registration(&c, Some(&reg))?;
            c.events.on_hosts_changed();
            return Ok(());
        }
        register_with(&c, &reg)
    })
}

/// See `MobileCore::push_unregister`.
pub fn push_unregister(ctx: &Arc<Ctx>) -> Completion<()> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let _order = lock(&c.push.order);
        withdraw(&c)?;
        keep_registration(&c, None)?;
        c.events.on_hosts_changed();
        Ok(())
    })
}

/// See `MobileCore::set_host_push`.
pub fn set_host_push(ctx: &Arc<Ctx>, host: String, on: bool) -> Result<(), CoreError> {
    let known = index::update(ctx, |f| match f.host_mut(&host) {
        Some(h) => {
            h.push = on;
            h.failure = None;
            true
        }
        None => false,
    })?;
    if !known {
        return Err(CoreError::NotPaired { host });
    }
    let c = Arc::clone(ctx);
    let _ = ctx.pool.spawn(move || {
        if on {
            set_up_host(&c, &host);
        } else {
            tear_down_host(&c, &host);
        }
        c.events.on_hosts_changed();
    });
    ctx.events.on_hosts_changed();
    Ok(())
}

/// A host's push state for `HostSummary::push` (the hosts module asks; a
/// read of `push.json`).
#[must_use]
pub fn host_push_state(ctx: &Arc<Ctx>, host: &str) -> PushState {
    let Ok(f) = index::load(ctx) else {
        return PushState::Failed {
            reason: "push state is damaged".into(),
        };
    };
    let Some(h) = f.host(host) else {
        return PushState::Off;
    };
    if !h.push || f.current.is_none() {
        return PushState::Off;
    }
    if let Some(code) = &h.failure {
        return PushState::Failed {
            reason: failure_text(code).into(),
        };
    }
    let told = f
        .relays
        .iter()
        .any(|r| Some(&r.url) == h.relay.as_ref() && r.told.contains(&h.id));
    if told {
        PushState::On
    } else {
        PushState::Pending
    }
}

/// See `MobileCore::push_vapid_key`: the VAPID public key of the relay
/// `host` uses (8.4: the shell hands it to the distributor), once known.
#[must_use]
pub fn vapid_key(ctx: &Arc<Ctx>, host: &str) -> Option<String> {
    let f = index::load(ctx).ok()?;
    let relay = f.host(host)?.relay.clone()?;
    f.relay(&relay)?.vapid.clone()
}

/// See `MobileCore::relay_push_info`: `GET /v1/push/providers` and
/// `GET /v1/push/vapid` (18.5, both unsigned) at the configured relay,
/// so the shells never fetch them themselves.
pub fn relay_push_info(ctx: &Arc<Ctx>) -> Completion<RelayPushInfo> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let url = crate::hosts::relay_url(&c).ok_or_else(|| CoreError::Invalid {
            detail: "no relay is set".into(),
        })?;
        let relay = RelayUrl::parse(&url).map_err(|_| CoreError::Invalid {
            detail: "the relay URL is not valid".into(),
        })?;
        let ex = link::backend(&c).exchange(&c, &relay);
        let unreachable = |_| CoreError::Unreachable {
            detail: "the relay could not be reached".into(),
        };
        let providers = relay::providers(&*ex, &relay).map_err(unreachable)?;
        let vapid_key = relay::vapid(&*ex, &relay).map_err(unreachable)?;
        Ok(RelayPushInfo {
            providers,
            vapid_key,
        })
    })
}

fn webpush_keys_inner(ctx: &Ctx) -> Result<WebPushKeys, CoreError> {
    let _g = lock(&ctx.push.keys);
    let svc = mp::push_service();
    let get = |n: &str| {
        ctx.keys
            .get(&svc, n)
            .map_err(|e| CoreError::platform(e.to_string()))
            .map(|v| v.map(Zeroizing::new))
    };
    let (private, auth) = (get(mp::WEBPUSH_PRIVATE)?, get(mp::WEBPUSH_AUTH)?);
    if let (Some(p), Some(a)) = (&private, &auth)
        && let (Ok(p), Ok(a)) = (<[u8; 32]>::try_from(&p[..]), <[u8; 16]>::try_from(&a[..]))
    {
        let p = Zeroizing::new(p);
        let public = webpush::public_of(&p).ok_or_else(|| CoreError::Storage {
            detail: "the stored Web Push key is invalid".into(),
        })?;
        return Ok(WebPushKeys {
            p256dh: b64_encode(&public),
            auth: b64_encode(&a),
        });
    }
    let s = webpush::new_secret().ok_or_else(|| CoreError::internal("key generation failed"))?;
    ctx.keys
        .put(&svc, mp::WEBPUSH_PRIVATE, &*s.private)
        .and_then(|()| ctx.keys.put(&svc, mp::WEBPUSH_AUTH, &*s.auth))
        .map_err(|e| CoreError::platform(e.to_string()))?;
    Ok(WebPushKeys {
        p256dh: b64_encode(&s.public),
        auth: b64_encode(&*s.auth),
    })
}

/// See `MobileCore::webpush_keys`: the phone's Web Push key pair and auth
/// secret, created on first use and kept in the key store (8.4).
pub fn webpush_keys(ctx: &Arc<Ctx>) -> Result<WebPushKeys, CoreError> {
    webpush_keys_inner(ctx)
}

/// See `MobileCore::missed_alerts`: one inbox read per relay with a
/// watch (8.3), notices opened under the watch's `K_notify`, those
/// already shown (push-seen.json) left out.
pub fn missed_alerts(ctx: &Arc<Ctx>) -> Completion<Vec<NotificationContent>> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let file = index::load(&c)?;
        let store = PushStoreAdapter(Arc::clone(&c.store));
        let dir = index::state_dir(&c);
        let now = c.clock.now_ms();
        let mut origins: Vec<String> = file.hosts.iter().filter_map(|h| h.relay.clone()).collect();
        origins.sort();
        origins.dedup();
        let mut out = Vec::new();
        let mut reached = false;
        for origin in origins {
            let Ok(relay) = RelayUrl::parse(&origin) else {
                continue;
            };
            let after = file.relay(&origin).map_or(0, |r| r.inbox_after);
            let ex = link::backend(&c).exchange(&c, &relay);
            let Ok(page) = relay::inbox(&c, &*ex, &relay, after) else {
                continue;
            };
            reached = true;
            for n in &page.notices {
                let Some(mut content) =
                    mp::open_notice_with(&file, &store, &n.handle, &n.sealed, now)
                else {
                    continue;
                };
                // The firing's time tells this outage from another of the
                // same host (the notice's bytes are the same each time).
                content.at_ms = n.fired_at;
                let id = content.event_id.clone();
                if let PushOpen::Notification { content } =
                    mp::record_notice(&dir, &id, n.fired_at, now, content)
                {
                    out.push(content);
                }
            }
            let _ = index::update(&c, |f| {
                if let Some(r) = f.relay_mut(&origin) {
                    r.inbox_after = r.inbox_after.max(page.next);
                }
            });
        }
        if !reached && file.hosts.iter().any(|h| h.relay.is_some()) {
            return Err(CoreError::Unreachable {
                detail: "no relay could be reached".into(),
            });
        }
        Ok(out)
    })
}

/// See `api::open_push`: the push crate over the adapted store (11.3).
pub fn open_push(
    state_dir: String,
    store: Arc<dyn PlatformKeyStore>,
    payload: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    hermitty_mobile_push::open_push(
        state_dir,
        Arc::new(PushStoreAdapter(store)),
        payload,
        now_ms,
    )
}

/// See `api::open_webpush`.
pub fn open_webpush(
    state_dir: String,
    store: Arc<dyn PlatformKeyStore>,
    body: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    hermitty_mobile_push::open_webpush(state_dir, Arc::new(PushStoreAdapter(store)), body, now_ms)
}
