//! Hosts, pairing, this device, settings, lifecycle state files and
//! ticket renewal (MHOSTS; mobile spec 5.2, 5.3, 5.8, 5.9, 6, 7.4, 12).
//!
//! - **State** ([`State`]): the known daemons (read from
//!   `<state>/device/daemons.json`, which the device agent writes), the
//!   ticket expiries, and the three files of this module under
//!   `<state>/mobile/`: `hosts.json`, `settings.json` and `last-view.json`
//!   (formats in [`model`], discipline in [`files`]). Everything the
//!   synchronous methods answer is in memory (11.1: no I/O under a lock,
//!   under 5 ms); files are read at start, on foreground and after each
//!   change, and written atomically by one writer at a time.
//! - **Damaged files** are refused and never repaired (6.3): the feature
//!   that needs the file is off (defaults shown, changes refused with
//!   `CoreError::Storage`), the reason is logged and shown in
//!   `diagnostics`.
//! - **The device key** is created on first use only: pairing, the device
//!   fingerprint, or a connection (through `Ctx::agent`); listing hosts and
//!   starting never create it.
//! - **Pairing** in both forms goes through the device agent; the short
//!   form needs the fingerprint step first: `pair_confirmed` is refused
//!   unless a `pair_check` of the same address and code showed that key
//!   (5.3 item 3, Phase 6 spec 7.6), so no proof is ever sent to a key the
//!   user did not compare.
//! - **Forgetting** (6.4) sends `DeviceLeave` first when asked and the host
//!   answers within 10 s, and deletes locally in every case.
//! - **Renewal** (7.4): `renew_tickets` for the platform's scheduled job and
//!   a foreground pass for tickets already due.

mod agent;
mod files;
mod grants;
pub(crate) mod model;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hermitty_crypto::KeyId;
use hermitty_crypto::zeroize::Zeroizing;
use hermitty_device_agent::{AgentError, PairOutcome};
use hermitty_grant::{Service, ServiceUrl};
use hermitty_pairing::{JoinUri, KnownDaemon, PairUri, Role};

use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{
    CoreError, DeviceRole, FingerprintCheck, HardwareLevel, HostAlert, HostSummary, LastView,
    LogLevel, PairInputKind, PairPreview, PushState, RenewReport, RoutePref, Settings, ThemeInfo,
    ThemeSource,
};

use agent::{AgentOps, RealAgent, host_error, pairing_error, route_pref};
use files::{FILE_CAP, Owner};
pub(crate) use grants::device_grant as service_grant;
use model::{HostsFile, LastViewFile, SettingsFile};

/// The pairing budget (dial, TLS, proof, `JoinFetch`).
const PAIR_BUDGET: Duration = Duration::from_secs(30);
/// How long "also tell the host" waits for the host (6.4).
const LEAVE_BUDGET: Duration = Duration::from_secs(10);
/// The budget of one scheduled renewal run (7.4).
const RENEW_RUN_BUDGET: Duration = Duration::from_secs(20);
/// One host's share of a renewal run at most.
const RENEW_HOST_BUDGET: Duration = Duration::from_secs(10);
/// The scheduled job renews tickets that expire within 12 h (7.4).
const RENEW_SCHEDULED_MS: u64 = 12 * HOUR_MS;
/// A ticket is due when less than 6 h remain (7.4, Phase 6 spec 8.4): the
/// device agent's own threshold.
const RENEW_DUE_MS: u64 = hermitty_device_agent::RENEW_BELOW_MS;
/// The foreground renewal pass runs at most this often.
const FOREGROUND_RENEW_EVERY_MS: u64 = 10 * 60 * 1000;
/// A fingerprint check stays valid this long (5.3 item 3).
const CHECK_VALID_MS: u64 = 10 * 60 * 1000;
/// Fingerprint checks remembered at most.
const CHECKS_MAX: usize = 8;
/// A typed host address (7.2: a host name or an IP literal with a port).
const ENDPOINT_MAX: usize = 255;
const HOUR_MS: u64 = 60 * 60 * 1000;

const HOSTS_FILE: &str = "hosts.json";
const SETTINGS_FILE: &str = "settings.json";
const LAST_VIEW_FILE: &str = "last-view.json";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------------- state

/// A file as loaded: its content, or why it was refused.
#[derive(Clone, Debug)]
enum Loaded<T> {
    Ok(T),
    Damaged(String),
}

impl<T: Default> Default for Loaded<T> {
    fn default() -> Self {
        Self::Ok(T::default())
    }
}

impl<T> Loaded<T> {
    fn ok(&self) -> Option<&T> {
        match self {
            Self::Ok(t) => Some(t),
            Self::Damaged(_) => None,
        }
    }

    fn status(&self, present: impl Fn(&T) -> bool) -> &'static str {
        match self {
            Self::Ok(t) if present(t) => "ok",
            Self::Ok(_) => "absent",
            Self::Damaged(_) => "refused",
        }
    }
}

/// A short-code fingerprint check the user may confirm (5.3 item 3).
#[derive(Clone, Debug)]
struct PendingCheck {
    endpoint: String,
    prefix: [u8; 4],
    key: [u8; 16],
    at_ms: u64,
}

#[derive(Debug, Default)]
struct Inner {
    known: Vec<KnownDaemon>,
    known_damaged: Option<String>,
    tickets: BTreeMap<[u8; 16], u64>,
    hosts: Loaded<HostsFile>,
    settings: Loaded<SettingsFile>,
    last_view: Loaded<Option<LastViewFile>>,
    checks: Vec<PendingCheck>,
    last_renew_ms: Option<u64>,
    renewing: bool,
    shut: bool,
}

/// The module's state in [`Ctx`] (MHOSTS's own type).
#[derive(Default)]
pub struct State {
    inner: Mutex<Inner>,
    /// One writer of the module's files at a time (held across their I/O;
    /// readers never take it).
    writing: Mutex<()>,
    #[cfg(test)]
    fake: Mutex<Option<Arc<dyn AgentOps>>>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let i = lock(&self.inner);
        f.debug_struct("State")
            .field("hosts", &i.known.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
impl State {
    /// Puts a fake device agent in place (tests).
    fn set_fake(&self, a: Arc<dyn AgentOps>) {
        *lock(&self.fake) = Some(a);
    }
}

fn ops(ctx: &Ctx) -> Arc<dyn AgentOps> {
    #[cfg(test)]
    if let Some(a) = lock(&ctx.hosts.fake).clone() {
        return a;
    }
    let _ = ctx;
    Arc::new(RealAgent)
}

fn inner(ctx: &Ctx) -> MutexGuard<'_, Inner> {
    lock(&ctx.hosts.inner)
}

fn state_root(ctx: &Ctx) -> PathBuf {
    PathBuf::from(&ctx.config.state_dir)
}

fn mobile_path(ctx: &Ctx, name: &str) -> PathBuf {
    state_root(ctx).join("mobile").join(name)
}

fn owner(ctx: &Ctx) -> Owner {
    Owner::of(&state_root(ctx))
}

fn log(ctx: &Ctx, level: LogLevel, message: &str) {
    ctx.events.on_log(level, message.to_owned());
}

fn storage(message: impl Into<String>) -> CoreError {
    CoreError::Storage {
        detail: message.into(),
    }
}

/// Reads one of this module's files: `None` when absent.
fn load<T>(
    ctx: &Ctx,
    name: &str,
    parse: fn(&[u8]) -> Result<T, model::Refusal>,
) -> Loaded<Option<T>> {
    match files::read(&mobile_path(ctx, name), FILE_CAP, owner(ctx)) {
        Ok(None) => Loaded::Ok(None),
        Ok(Some(b)) => match parse(&b) {
            Ok(t) => Loaded::Ok(Some(t)),
            Err(why) => Loaded::Damaged(format!("{name}: {why}")),
        },
        Err(e) => Loaded::Damaged(e.0),
    }
}

/// Re-reads the known daemons and this module's files (no lock held
/// across the reads), and logs a refused file.
fn reload(ctx: &Ctx) {
    let known = ops(ctx).known(ctx);
    let hosts = match load(ctx, HOSTS_FILE, HostsFile::from_json) {
        Loaded::Ok(h) => Loaded::Ok(h.unwrap_or_default()),
        Loaded::Damaged(w) => Loaded::Damaged(w),
    };
    let settings = match load(ctx, SETTINGS_FILE, SettingsFile::from_json) {
        Loaded::Ok(s) => Loaded::Ok(s.unwrap_or_default()),
        Loaded::Damaged(w) => Loaded::Damaged(w),
    };
    let last_view = load(ctx, LAST_VIEW_FILE, LastViewFile::from_json);
    let mut refused: Vec<String> = Vec::new();
    {
        let mut i = inner(ctx);
        match known {
            Ok(k) => {
                i.known = k.daemons;
                i.known_damaged = None;
            }
            Err(e) => {
                i.known = Vec::new();
                let why = format!("daemons.json: {e}");
                refused.push(why.clone());
                i.known_damaged = Some(why);
            }
        }
        if let Loaded::Damaged(w) = &hosts {
            refused.push(w.clone());
        }
        if let Loaded::Damaged(w) = &settings {
            refused.push(w.clone());
        }
        if let Loaded::Damaged(w) = &last_view {
            refused.push(w.clone());
        }
        i.hosts = hosts;
        i.settings = settings;
        i.last_view = last_view;
    }
    for r in refused {
        log(
            ctx,
            LogLevel::Warn,
            &format!("a state file was refused: {r}"),
        );
    }
}

/// Re-reads the ticket expiries of the hosts with a hosted route (key-store
/// reads; on a pool thread).
fn refresh_tickets(ctx: &Ctx) {
    let ids: Vec<KeyId> = inner(ctx)
        .known
        .iter()
        .filter(|d| d.broker.is_some())
        .map(|d| d.key.key_id())
        .collect();
    if ids.is_empty() {
        inner(ctx).tickets.clear();
        return;
    }
    let a = ops(ctx);
    let tickets: BTreeMap<[u8; 16], u64> = ids
        .iter()
        .filter_map(|id| a.ticket_expiry(ctx, id).map(|x| (id.0, x)))
        .collect();
    inner(ctx).tickets = tickets;
}

fn spawn(ctx: &Arc<Ctx>, f: impl FnOnce(&Arc<Ctx>) + Send + 'static) {
    let c = Arc::clone(ctx);
    let _ = ctx.pool.spawn(move || f(&c));
}

/// Called once by `MobileCore::new` (no network; 17: ≤ 30 ms). Succeeds
/// with nothing stored and with refused files (the features that need
/// them are off). Creates no device key.
pub fn start(ctx: &Arc<Ctx>) -> Result<(), CoreError> {
    reload(ctx);
    if inner(ctx).known.iter().any(|d| d.broker.is_some()) {
        spawn(ctx, |c| {
            refresh_tickets(c);
            c.events.on_hosts_changed();
        });
    }
    Ok(())
}

/// Every [`Signal`] (lifecycle, 12.2, and other modules' news). Returns at
/// once; the work runs on the pool.
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    match s {
        Signal::Foreground => {
            if inner(ctx).shut {
                return;
            }
            spawn(ctx, |c| {
                reload(c);
                refresh_tickets(c);
                c.events.on_hosts_changed();
                let now = c.clock.now_ms();
                let due = {
                    let mut i = inner(c);
                    let due = !i.renewing
                        && i.last_renew_ms
                            .is_none_or(|t| now.saturating_sub(t) >= FOREGROUND_RENEW_EVERY_MS);
                    if due {
                        i.renewing = true;
                        i.last_renew_ms = Some(now);
                    }
                    due
                };
                if due {
                    let _ = renew_due(c, RENEW_DUE_MS);
                    inner(c).renewing = false;
                    c.flush_rekeys();
                }
            });
        }
        Signal::HostConnected { host } => {
            let host = host.clone();
            spawn(ctx, move |c| {
                let now = c.clock.now_ms();
                if modify_hosts(c, |f| {
                    if f.get(&host).is_some() {
                        f.entry(&host, false).last_connected_ms = Some(now);
                    }
                })
                .is_err()
                {
                    log(c, LogLevel::Warn, "the last connection time was not saved");
                }
                if let Some(id) = parse_id(&host) {
                    let x = ops(c).ticket_expiry(c, &id);
                    let mut i = inner(c);
                    match x {
                        Some(x) => i.tickets.insert(id.0, x),
                        None => i.tickets.remove(&id.0),
                    };
                }
                c.events.on_hosts_changed();
            });
        }
        Signal::NotifyEpoch { .. } => spawn(ctx, |c| {
            // The epoch and any rotation live in daemons.json.
            reload(c);
            c.events.on_hosts_changed();
        }),
        Signal::ViewChanged { view, scroll } => {
            let (view, scroll) = (view.clone(), *scroll);
            spawn(ctx, move |c| {
                if let Err(e) = save_last_view(c, view.as_ref(), scroll) {
                    log(
                        c,
                        LogLevel::Warn,
                        &format!("the last view was not saved: {e}"),
                    );
                }
            });
        }
        Signal::KeyChanged { host } => {
            let host = host.clone();
            spawn(ctx, move |c| {
                let known = parse_id(&host).is_some_and(|id| find(&inner(c), &id).is_some());
                if !known {
                    return;
                }
                let now = c.clock.now_ms();
                if modify_hosts(c, |f| f.entry(&host, false).key_changed_ms = Some(now)).is_err() {
                    log(c, LogLevel::Warn, "the key change mark was not saved");
                }
                c.events.on_host_alert(host, HostAlert::KeyChanged);
                c.events.on_hosts_changed();
            });
        }
        Signal::HostRevoked { host } => {
            let host = host.clone();
            spawn(ctx, move |c| {
                let known = parse_id(&host).is_some_and(|id| find(&inner(c), &id).is_some());
                if !known {
                    return;
                }
                let now = c.clock.now_ms();
                if let Err(w) = modify_hosts(c, |f| f.entry(&host, false).revoked_ms = Some(now)) {
                    log(
                        c,
                        LogLevel::Warn,
                        &format!("the revoked mark was not saved: {w}"),
                    );
                }
                c.events.on_host_alert(host, HostAlert::Revoked);
                c.events.on_hosts_changed();
            });
        }
        // Synchronous (the connection's `HostConnected` follows at once and
        // must find the new id): `hosts.json` and `last-view.json` move to
        // the new id.
        Signal::HostRekeyed { old, new } => rekey(ctx, old, new),
        Signal::Shutdown => inner(ctx).shut = true,
        Signal::Background
        | Signal::NetworkChanged(_)
        | Signal::MemoryWarning
        | Signal::HostPaired { .. }
        | Signal::HostForgotten { .. }
        | Signal::EverythingForgotten
        | Signal::SettingsChanged => {}
    }
}

/// Rewrites `hosts.json` through `f` (one writer at a time). A refused
/// file is never overwritten. Entries of daemons no longer known are
/// dropped on the way.
fn modify_hosts<R>(ctx: &Ctx, f: impl FnOnce(&mut HostsFile) -> R) -> Result<R, CoreError> {
    let _w = lock(&ctx.hosts.writing);
    let (mut file, known) = {
        let i = inner(ctx);
        let file = match &i.hosts {
            Loaded::Ok(h) => h.clone(),
            Loaded::Damaged(w) => {
                return Err(storage(format!(
                    "the host list file was refused ({w}): forget everything to start again"
                )));
            }
        };
        let known: Option<Vec<String>> = i
            .known_damaged
            .is_none()
            .then(|| i.known.iter().map(|d| d.key.key_id().hex()).collect());
        (file, known)
    };
    let r = f(&mut file);
    if let Some(k) = known {
        file.hosts.retain(|h| k.contains(&h.id));
    }
    let b = file
        .to_json()
        .map_err(|w| storage(format!("{HOSTS_FILE}: {w}")))?;
    files::write(&mobile_path(ctx, HOSTS_FILE), &b, FILE_CAP, owner(ctx))
        .map_err(|e| storage(e.0))?;
    inner(ctx).hosts = Loaded::Ok(file);
    Ok(r)
}

/// Rewrites `settings.json` through `f`; a refused file is never
/// overwritten.
fn modify_settings(
    ctx: &Ctx,
    f: impl FnOnce(&SettingsFile) -> Result<SettingsFile, CoreError>,
) -> Result<(), CoreError> {
    let _w = lock(&ctx.hosts.writing);
    let current = match &inner(ctx).settings {
        Loaded::Ok(s) => s.clone(),
        Loaded::Damaged(w) => {
            return Err(storage(format!(
                "the settings file was refused ({w}): forget everything to start again"
            )));
        }
    };
    let next = f(&current)?;
    let b = next.to_json().map_err(|w| CoreError::Invalid {
        detail: format!("the settings are not valid: {w}"),
    })?;
    files::write(&mobile_path(ctx, SETTINGS_FILE), &b, FILE_CAP, owner(ctx))
        .map_err(|e| storage(e.0))?;
    inner(ctx).settings = Loaded::Ok(next);
    Ok(())
}

// --------------------------------------------------------------- summaries

fn parse_id(s: &str) -> Option<KeyId> {
    if !model::is_host_id(s) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(KeyId(out))
}

fn host_id(s: &str) -> Result<KeyId, CoreError> {
    parse_id(s).ok_or_else(|| CoreError::Invalid {
        detail: "this is not a host id".to_owned(),
    })
}

fn role(r: Role) -> DeviceRole {
    match r {
        Role::ReadOnly => DeviceRole::ReadOnly,
        Role::ReadWrite => DeviceRole::ReadWrite,
        Role::Admin => DeviceRole::Admin,
    }
}

fn summary(i: &Inner, d: &KnownDaemon) -> HostSummary {
    let id = d.key.key_id();
    let hex = id.hex();
    let entry = i.hosts.ok().and_then(|h| h.get(&hex));
    // The per-host switch is push.json's (`set_host_push`, read by
    // `with_push`); hosts.json's copy is only the default it was paired
    // with and is not kept in step, so it must not hide a host whose
    // notifications were turned on later.
    let push_on = i.settings.ok().is_some_and(|s| s.push_enabled);
    HostSummary {
        id: hex.clone(),
        name: d.name.clone(),
        label: entry.and_then(|e| e.label.clone()),
        fingerprint: hermitty_session_client::fingerprint(&id.0),
        // 7.3: never more than the pairing gave, never more than the host
        // last allowed (a lowered role shows after a restart too).
        role: entry
            .and_then(|e| e.role)
            .map_or(role(d.role), |r| crate::conn::lower(role(d.role), r.into())),
        endpoints: d.endpoints.clone(),
        hosted: d.broker.is_some(),
        route_pref: entry.map_or(RoutePref::Auto, |e| e.route.into()),
        ticket_expires_ms: i.tickets.get(&id.0).copied(),
        key_changed: d.key_changed.is_some() || entry.is_some_and(|e| e.key_changed_ms.is_some()),
        rotating: d.next_key.is_some(),
        // The registration state is the push module's (push.json), filled
        // in by `with_push` outside this module's lock.
        push: if push_on {
            PushState::Pending
        } else {
            PushState::Off
        },
        last_connected_ms: entry.and_then(|e| e.last_connected_ms),
        revoked: entry.is_some_and(|e| e.revoked_ms.is_some()),
    }
}

fn find<'a>(i: &'a Inner, id: &KeyId) -> Option<&'a KnownDaemon> {
    i.known.iter().find(|d| d.key.key_id() == *id)
}

/// The push module's registration state for a summary whose
/// notifications are wanted (`push.json`, read without this module's lock).
fn with_push(ctx: &Arc<Ctx>, mut s: HostSummary) -> HostSummary {
    if s.push != PushState::Off {
        s.push = crate::push::host_push_state(ctx, &s.id);
    }
    s
}

/// See `MobileCore::hosts`.
pub fn hosts(ctx: &Arc<Ctx>) -> Vec<HostSummary> {
    let all: Vec<HostSummary> = {
        let i = inner(ctx);
        i.known.iter().map(|d| summary(&i, d)).collect()
    };
    all.into_iter().map(|s| with_push(ctx, s)).collect()
}

/// See `MobileCore::host`.
pub fn host(ctx: &Arc<Ctx>, id: String) -> Option<HostSummary> {
    let id = parse_id(&id)?;
    let s = {
        let i = inner(ctx);
        find(&i, &id).map(|d| summary(&i, d))
    }?;
    Some(with_push(ctx, s))
}

/// Whether `id` refused this device as not paired (`revoked_ms`, set on
/// `Signal::HostRevoked`, cleared by pairing again): connects are refused
/// before any network use.
pub(crate) fn is_revoked(ctx: &Ctx, id: &str) -> bool {
    inner(ctx)
        .hosts
        .ok()
        .and_then(|h| h.get(id))
        .is_some_and(|e| e.revoked_ms.is_some())
}

/// The role this device was paired with on `id` (`daemons.json`), not
/// lowered: what a new connection asks for at most (the term module).
pub(crate) fn paired_role(ctx: &Ctx, id: &str) -> Option<DeviceRole> {
    let id = parse_id(id)?;
    find(&inner(ctx), &id).map(|d| role(d.role))
}

/// A connection to the paired host `id` (one that answered a request)
/// gave this device `now` (7.3): recorded in `hosts.json` when it changed,
/// so the host list and a session header show it, after a restart too;
/// `on_hosts_changed` fires then. A lowered role and one raised again are
/// both recorded.
pub(crate) fn role_reported(ctx: &Ctx, id: &str, now: DeviceRole) {
    let Some(key) = parse_id(id) else { return };
    let want = model::RoleJson::from(now);
    {
        let i = inner(ctx);
        if i.shut || find(&i, &key).is_none() {
            return;
        }
        let same = i.hosts.ok().and_then(|h| h.get(id)).and_then(|e| e.role) == Some(want);
        if same {
            return;
        }
    }
    match modify_hosts(ctx, |f| f.entry(id, false).role = Some(want)) {
        Ok(()) => ctx.events.on_hosts_changed(),
        Err(w) => log(
            ctx,
            LogLevel::Warn,
            &format!("the host's role was not saved: {w}"),
        ),
    }
}

/// A host's id changed after a promoted rotation (7.3): its `hosts.json`
/// entry and `last-view.json` move to the new id (fields kept), the
/// ticket expiry is read again.
fn rekey(ctx: &Arc<Ctx>, old: &str, new: &str) {
    if parse_id(old).is_none() || parse_id(new).is_none() {
        return;
    }
    reload(ctx);
    let moved = modify_hosts(ctx, |f| f.rekey(old, new));
    if moved.is_err() {
        log(ctx, LogLevel::Warn, "the host list file was not re-keyed");
    }
    let view = inner(ctx)
        .last_view
        .ok()
        .and_then(|v| v.as_ref().filter(|v| v.host == old).cloned());
    if let Some(v) = view {
        let mut r = v.to_record();
        r.host = new.to_owned();
        if save_last_view(ctx, Some(&r), v.scroll).is_err() {
            log(ctx, LogLevel::Warn, "the last view was not re-keyed");
        }
    }
    refresh_tickets(ctx);
    ctx.events.on_hosts_changed();
}

/// The relay URL the user set, without its credential (5.8); `None` when
/// unset or the settings file was refused.
pub(crate) fn relay_url(ctx: &Ctx) -> Option<String> {
    inner(ctx).settings.ok().and_then(|s| s.relay_url.clone())
}

/// The device name the device agent sends when pairing (5.3 item 5): the
/// user's label from the settings, else the platform's name.
pub(crate) fn device_name(ctx: &Ctx) -> String {
    let label = inner(ctx)
        .settings
        .ok()
        .and_then(|s| s.device_label.clone());
    label.unwrap_or_else(|| platform_name(ctx))
}

fn known_host(ctx: &Ctx, id: &str) -> Result<KeyId, CoreError> {
    let k = host_id(id)?;
    if find(&inner(ctx), &k).is_none() {
        return Err(CoreError::NotPaired {
            host: id.to_owned(),
        });
    }
    Ok(k)
}

/// See `MobileCore::set_host_label`. An empty label clears it.
pub fn set_host_label(ctx: &Arc<Ctx>, id: String, label: Option<String>) -> Result<(), CoreError> {
    known_host(ctx, &id)?;
    let label = label.map(|l| l.trim().to_owned()).filter(|l| !l.is_empty());
    if label.as_deref().is_some_and(|l| !model::is_label(l)) {
        return Err(CoreError::Invalid {
            detail: "a label is at most 64 bytes without control characters".to_owned(),
        });
    }
    let push = push_default(ctx);
    modify_hosts(ctx, |f| f.entry(&id, push).label = label)?;
    ctx.events.on_hosts_changed();
    Ok(())
}

/// See `MobileCore::set_route_pref`.
pub fn set_route_pref(ctx: &Arc<Ctx>, id: String, pref: RoutePref) -> Result<(), CoreError> {
    known_host(ctx, &id)?;
    let push = push_default(ctx);
    modify_hosts(ctx, |f| f.entry(&id, push).route = pref.into())?;
    ctx.events.on_hosts_changed();
    Ok(())
}

fn push_default(ctx: &Ctx) -> bool {
    push_enabled(ctx)
}

/// `Settings.push_enabled` (5.8; false when nothing is saved or the file
/// was refused): the push module registers only while it is on (8.2).
pub(crate) fn push_enabled(ctx: &Ctx) -> bool {
    inner(ctx).settings.ok().is_some_and(|s| s.push_enabled)
}

fn host_route(ctx: &Ctx, id: &str) -> RoutePref {
    inner(ctx)
        .hosts
        .ok()
        .and_then(|h| h.get(id))
        .map_or(RoutePref::Auto, |e| e.route.into())
}

// -------------------------------------------------------------- this device

/// See `MobileCore::device_fingerprint`: creates the device key if absent
/// (6.1).
pub fn device_fingerprint(ctx: &Arc<Ctx>) -> Result<String, CoreError> {
    let s = ctx.signer.signer()?;
    Ok(hermitty_session_client::fingerprint(&s.key_id().0))
}

/// See `MobileCore::device_hardware`.
pub fn device_hardware(ctx: &Arc<Ctx>) -> HardwareLevel {
    crate::api::platform::hardware_level(&ctx.signer)
}

/// The key-store services the core writes (6.2), purged by "Forget all
/// hosts and keys" (6.4).
fn key_services() -> [String; 5] {
    let app = hermitty_brand::APP_ID;
    ["relay", "services", "grants", "sync", "push"].map(|s| format!("{app}.{s}"))
}

/// See `MobileCore::forget_everything` (6.4): every host is told
/// (`DeviceLeave`, 10 s, all at once) and forgotten, the other modules
/// hear `EverythingForgotten` while the device key still exists (the push
/// module's best-effort unregistering signs with it), then the device key,
/// every key-store service of the core and the state directories go.
/// Every step runs; the first failure is returned at the end.
pub fn forget_everything(ctx: &Arc<Ctx>) -> Completion<()> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let ctx = &c;
        let a = ops(ctx);
        let hosts: Vec<(KeyId, RoutePref, bool)> = {
            let i = inner(ctx);
            i.known
                .iter()
                .map(|d| {
                    let id = d.key.key_id();
                    let e = i.hosts.ok().and_then(|h| h.get(&id.hex()));
                    let changed =
                        d.key_changed.is_some() || e.is_some_and(|e| e.key_changed_ms.is_some());
                    (id, e.map_or(RoutePref::Auto, |e| e.route.into()), changed)
                })
                .collect()
        };
        let deadline = Instant::now() + LEAVE_BUDGET;
        std::thread::scope(|s| {
            for (id, pref, changed) in &hosts {
                if *changed {
                    continue;
                }
                let a = &a;
                s.spawn(move || {
                    let _ = a.leave(ctx, id, route_pref(*pref), deadline);
                });
            }
        });
        let mut first: Option<CoreError> = None;
        let mut keep = |r: Result<(), CoreError>| {
            if let Err(e) = r {
                first.get_or_insert(e);
            }
        };
        for (id, _, _) in &hosts {
            // Under its current id when the leave found a promoted rotation.
            let current = ctx.take_rekey(id).unwrap_or(*id);
            keep(
                a.forget(ctx, &current)
                    .map_err(|e| host_error(e, &id.hex())),
            );
        }
        ctx.discard_rekeys();
        // The modules act while the device key still exists (the push
        // module deletes its relay registrations, signed with it).
        ctx.broadcast(&Signal::EverythingForgotten);
        keep(ctx.signer.delete());
        // No agent keeps the old key: the next use makes a new one.
        ctx.reset_agent();
        for svc in key_services() {
            keep(
                ctx.keychain
                    .purge(&svc)
                    .map(|_| ())
                    .map_err(|e| CoreError::platform(e.to_string())),
            );
        }
        {
            let _w = lock(&ctx.hosts.writing);
            let root = state_root(ctx);
            for d in ["mobile", "device"] {
                keep(files::remove_tree(&root.join(d)).map_err(|e| storage(e.0)));
            }
            let mut i = inner(ctx);
            let shut = i.shut;
            *i = Inner {
                shut,
                ..Inner::default()
            };
        }
        ctx.events.on_hosts_changed();
        first.map_or(Ok(()), Err)
    })
}

/// See `MobileCore::forget_host` (6.4). With `tell_host`, `DeviceLeave`
/// first when the host answers within 10 s (not to a host whose key
/// changed); the local deletion happens in every case.
pub fn forget_host(ctx: &Arc<Ctx>, id: String, tell_host: bool) -> Completion<()> {
    let key = match known_host(ctx, &id) {
        Ok(k) => k,
        Err(e) => return Completion::err(e),
    };
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let ctx = &c;
        let a = ops(ctx);
        let changed = host(ctx, id.clone()).is_some_and(|h| h.key_changed);
        if tell_host && !changed {
            let pref = route_pref(host_route(ctx, &id));
            if a.leave(ctx, &key, pref, Instant::now() + LEAVE_BUDGET)
                .is_err()
            {
                log(
                    ctx,
                    LogLevel::Info,
                    "the host could not be told: it is forgotten on this device only",
                );
            }
        }
        // Under its current id when the leave found a promoted rotation.
        let current = ctx.take_rekey(&key).unwrap_or(key);
        let forgot = a.forget(ctx, &current).map_err(|e| host_error(e, &id));
        {
            let mut i = inner(ctx);
            i.known
                .retain(|d| d.key.key_id() != key && d.key.key_id() != current);
            i.tickets.remove(&key.0);
            i.tickets.remove(&current.0);
        }
        let new = current.hex();
        if modify_hosts(ctx, |f| {
            f.remove(&id);
            f.remove(&new);
        })
        .is_err()
        {
            log(ctx, LogLevel::Warn, "the host list file was not updated");
        }
        let viewing = inner(ctx)
            .last_view
            .ok()
            .is_some_and(|v| v.as_ref().is_some_and(|v| v.host == id));
        if viewing {
            let _ = save_last_view(ctx, None, None);
        }
        reload(ctx);
        ctx.broadcast(&Signal::HostForgotten { host: id.clone() });
        ctx.events.on_hosts_changed();
        forgot
    })
}

// ----------------------------------------------------------------- pairing

/// Records a finished pairing: the host list, theme sync join material,
/// the other modules and the shell.
fn finish_pairing(ctx: &Arc<Ctx>, out: PairOutcome) -> Result<HostSummary, CoreError> {
    let id = out.daemon.key.key_id();
    let hex = id.hex();
    reload(ctx);
    {
        // The agent saved the entry; a list that does not show it yet (a
        // refused daemons.json) still answers this pairing.
        let mut i = inner(ctx);
        if find(&i, &id).is_none() && i.known_damaged.is_none() {
            i.known.push(out.daemon.clone());
        }
    }
    let push = push_default(ctx);
    if modify_hosts(ctx, |f| {
        let e = f.entry(&hex, push);
        e.key_changed_ms = None;
        e.revoked_ms = None;
        // The new pairing's role holds until a connection says otherwise.
        e.role = None;
    })
    .is_err()
    {
        log(ctx, LogLevel::Warn, "the host list file was not updated");
    }
    if let Some(j) = out.join
        && crate::sync::join_from_pairing(ctx, j).is_err()
    {
        log(ctx, LogLevel::Warn, "joining theme sync at pairing failed");
    }
    if out.daemon.broker.is_some() {
        let x = ops(ctx).ticket_expiry(ctx, &id);
        if let Some(x) = x {
            inner(ctx).tickets.insert(id.0, x);
        }
    }
    let s = {
        let i = inner(ctx);
        summary(&i, find(&i, &id).unwrap_or(&out.daemon))
    };
    ctx.broadcast(&Signal::HostPaired { host: hex });
    let s = with_push(ctx, s);
    ctx.events.on_hosts_changed();
    Ok(s)
}

/// See `MobileCore::pair` (5.3 items 1, 2).
pub fn pair(ctx: &Arc<Ctx>, uri: String) -> Completion<HostSummary> {
    let uri = Zeroizing::new(uri.trim().to_owned());
    let parsed = match PairUri::parse(&uri) {
        Ok(p) => p,
        Err(_) => {
            let message = if JoinUri::parse(&uri).is_ok() {
                "this is a theme sync code: join it in the settings"
            } else {
                "this is not a pairing code"
            };
            return Completion::err(CoreError::Invalid {
                detail: message.to_owned(),
            });
        }
    };
    if parsed.expires_ms <= ctx.clock.now_ms() {
        return Completion::err(CoreError::Expired {
            detail: "the invitation has expired".to_owned(),
        });
    }
    let join = parsed.join.is_some();
    drop(parsed);
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let out = ops(&c)
            .pair_uri(&c, &uri, join, Instant::now() + PAIR_BUDGET)
            .map_err(pairing_error)?;
        finish_pairing(&c, out)
    })
}

fn check_endpoint(endpoint: &str) -> Result<String, CoreError> {
    let e = endpoint.trim();
    if e.is_empty() || e.len() > ENDPOINT_MAX || !e.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(CoreError::Invalid {
            detail: "this is not a host address".to_owned(),
        });
    }
    Ok(e.to_owned())
}

fn check_code(code: &str) -> Result<[u8; 4], CoreError> {
    hermitty_pairing::short_code_decode(code.trim())
        .map(|(prefix, secret)| {
            drop(Zeroizing::new(secret));
            prefix
        })
        .map_err(|_| CoreError::Invalid {
            detail: "this is not a valid short code".to_owned(),
        })
}

/// See `MobileCore::pair_check`: dials unpinned, sends nothing, and
/// remembers the key shown for `pair_confirmed`.
pub fn pair_check(
    ctx: &Arc<Ctx>,
    endpoint: String,
    short_code: String,
) -> Completion<FingerprintCheck> {
    let code = Zeroizing::new(short_code);
    let (endpoint, prefix) =
        match check_endpoint(&endpoint).and_then(|e| Ok((e, check_code(&code)?))) {
            Ok(v) => v,
            Err(e) => return Completion::err(e),
        };
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let key = ops(&c)
            .pair_check(&c, &endpoint, code.trim(), Instant::now() + PAIR_BUDGET)
            .map_err(pairing_error)?;
        let at_ms = c.clock.now_ms();
        {
            let mut i = inner(&c);
            i.checks
                .retain(|p| !(p.endpoint == endpoint && p.prefix == prefix));
            if i.checks.len() >= CHECKS_MAX {
                i.checks.remove(0);
            }
            i.checks.push(PendingCheck {
                endpoint: endpoint.clone(),
                prefix,
                key,
                at_ms,
            });
        }
        Ok(FingerprintCheck {
            key_id: KeyId(key).hex(),
            fingerprint: hermitty_session_client::fingerprint(&key),
            endpoint,
            // Nothing sent, nothing named (see the field).
            daemon_name: None,
        })
    })
}

/// See `MobileCore::pair_confirmed`: only after a `pair_check` of the same
/// address and code showed `key_id` (10 minutes at most); dials pinned to
/// that key and sends the proof.
pub fn pair_confirmed(
    ctx: &Arc<Ctx>,
    endpoint: String,
    short_code: String,
    key_id: String,
) -> Completion<HostSummary> {
    let code = Zeroizing::new(short_code);
    let checked = check_endpoint(&endpoint)
        .and_then(|e| Ok((e, check_code(&code)?, host_id(key_id.trim())?)));
    let (endpoint, prefix, key) = match checked {
        Ok(v) => v,
        Err(e) => return Completion::err(e),
    };
    let now = ctx.clock.now_ms();
    let seen = inner(ctx).checks.iter().any(|p| {
        p.endpoint == endpoint
            && p.prefix == prefix
            && p.key == key.0
            && now.saturating_sub(p.at_ms) <= CHECK_VALID_MS
    });
    if !seen {
        return Completion::err(CoreError::Invalid {
            detail: "compare the fingerprint first: check the code again".to_owned(),
        });
    }
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let out = ops(&c)
            .pair_short(
                &c,
                &endpoint,
                code.trim(),
                key.0,
                Instant::now() + PAIR_BUDGET,
            )
            .map_err(pairing_error)?;
        inner(&c)
            .checks
            .retain(|p| !(p.endpoint == endpoint && p.prefix == prefix));
        finish_pairing(&c, out)
    })
}

/// See `api::parse_pair_input` (offline).
pub fn parse_pair_input(text: String) -> PairPreview {
    let text = Zeroizing::new(text);
    let t = text.trim();
    let mut p = PairPreview {
        kind: PairInputKind::Unknown,
        daemon_name: None,
        fingerprint: None,
        role: None,
        expires_ms: None,
        direct: Vec::new(),
        hosted: false,
        joins_sync: false,
    };
    if let Ok(u) = PairUri::parse(t) {
        p.kind = PairInputKind::Invitation;
        p.daemon_name = Some(u.daemon_name.clone());
        p.fingerprint = Some(hermitty_session_client::fingerprint(&u.daemon_key_id.0));
        p.role = Some(role(u.role));
        p.expires_ms = Some(u.expires_ms);
        p.direct = u.endpoints.clone();
        p.hosted = u.broker.is_some();
        p.joins_sync = u.join.is_some();
    } else if let Ok(j) = JoinUri::parse(t) {
        p.kind = PairInputKind::SyncJoin;
        p.expires_ms = Some(j.expires_ms);
    }
    p
}

/// See `api::fingerprint_of`.
pub fn fingerprint_of(key_id: String) -> Result<String, CoreError> {
    let k = host_id(key_id.trim())?;
    Ok(hermitty_session_client::fingerprint(&k.0))
}

// --------------------------------------------------------------- last view

/// See `MobileCore::last_view`: `None` when nothing is saved, the file was
/// refused, or its host was forgotten.
pub fn last_view(ctx: &Arc<Ctx>) -> Option<LastView> {
    let i = inner(ctx);
    let v = i.last_view.ok()?.as_ref()?;
    let id = parse_id(&v.host)?;
    find(&i, &id)?;
    Some(v.to_record())
}

/// Saves (or with `None` removes) `last-view.json` and the host's last
/// session and pane in `hosts.json` (5.9, 6.3). The term module reports
/// what is on screen through a signal the integration owner adds (see the
/// module's report); until then only forgetting calls this.
pub(crate) fn save_last_view(
    ctx: &Ctx,
    view: Option<&LastView>,
    scroll: Option<u64>,
) -> Result<(), CoreError> {
    let path = mobile_path(ctx, LAST_VIEW_FILE);
    let Some(v) = view else {
        let _w = lock(&ctx.hosts.writing);
        if let Loaded::Damaged(w) = &inner(ctx).last_view {
            return Err(storage(format!("the last view file was refused ({w})")));
        }
        files::remove(&path, owner(ctx)).map_err(|e| storage(e.0))?;
        inner(ctx).last_view = Loaded::Ok(None);
        return Ok(());
    };
    known_host(ctx, &v.host)?;
    let file = LastViewFile::of(v, scroll);
    let b = file.to_json().map_err(|w| CoreError::Invalid {
        detail: format!("the last view is not valid: {w}"),
    })?;
    {
        let _w = lock(&ctx.hosts.writing);
        if let Loaded::Damaged(w) = &inner(ctx).last_view {
            return Err(storage(format!("the last view file was refused ({w})")));
        }
        files::write(&path, &b, FILE_CAP, owner(ctx)).map_err(|e| storage(e.0))?;
        inner(ctx).last_view = Loaded::Ok(Some(file));
    }
    let push = push_default(ctx);
    modify_hosts(ctx, |f| {
        let e = f.entry(&v.host, push);
        e.last_session = Some(v.session.clone());
        e.last_pane = v.pane;
    })
}

// ---------------------------------------------------------------- settings

fn platform_name(ctx: &Ctx) -> String {
    let n = hermitty_session_proto::text::sanitize(&ctx.config.device_name, model::LABEL_MAX);
    if n.trim().is_empty() {
        hermitty_brand::PRODUCT_NAME.to_owned()
    } else {
        n
    }
}

/// See `MobileCore::settings`: the defaults of 5.8 when nothing is saved
/// or the file was refused.
pub fn settings(ctx: &Arc<Ctx>) -> Settings {
    let s = inner(ctx).settings.ok().cloned().unwrap_or_default();
    s.to_record(&platform_name(ctx))
}

/// See `MobileCore::update_settings`: checks every value, ignores the
/// `*_redacted` fields, keeps the service URLs.
pub fn update_settings(ctx: &Arc<Ctx>, settings: Settings) -> Result<(), CoreError> {
    let name = platform_name(ctx);
    modify_settings(ctx, |cur| {
        let next = cur.with_record(&settings, &name);
        next.check().map_err(|w| CoreError::Invalid {
            detail: format!("the settings are not valid: {w}"),
        })?;
        Ok(next)
    })?;
    ctx.broadcast(&Signal::SettingsChanged);
    Ok(())
}

/// Stores a service URL: the URL without credential in `settings.json`,
/// the credential in the key store (`<APP_ID>.services`, the service's
/// name; 6.2), `None` removes both.
fn set_service_url(ctx: &Ctx, kind: Service, url: Option<&str>) -> Result<(), CoreError> {
    let parsed = match url.map(str::trim).filter(|u| !u.is_empty()) {
        None => None,
        Some(u) => Some(ServiceUrl::parse(u, kind).map_err(|_| {
            CoreError::Invalid {
                detail: match kind {
                    Service::Relay => "this is not a valid relay URL",
                    _ => "this is not a valid sync URL",
                }
                .to_owned(),
            }
        })?),
    };
    if let Loaded::Damaged(w) = &inner(ctx).settings {
        return Err(storage(format!(
            "the settings file was refused ({w}): forget everything to start again"
        )));
    }
    let svc = format!("{}.services", hermitty_brand::APP_ID);
    let name = kind.as_str();
    let cred = parsed.as_ref().and_then(|p| p.credential());
    match cred {
        Some(c) => ctx.keychain.set(&svc, name, c),
        None => ctx.keychain.delete(&svc, name),
    }
    .map_err(|e| CoreError::platform(e.to_string()))?;
    let base = parsed.as_ref().map(ServiceUrl::base);
    let has_cred = cred.is_some();
    modify_settings(ctx, |cur| {
        let mut next = cur.clone();
        match kind {
            Service::Relay => {
                next.relay_url = base;
                next.relay_credential = has_cred;
            }
            _ => {
                next.sync_url = base;
                next.sync_credential = has_cred;
            }
        }
        Ok(next)
    })
}

/// See `MobileCore::set_relay_url` (5.8).
pub fn set_relay_url(ctx: &Arc<Ctx>, url: Option<String>) -> Completion<()> {
    let url = url.map(Zeroizing::new);
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        set_service_url(&c, Service::Relay, url.as_deref().map(String::as_str))?;
        c.broadcast(&Signal::SettingsChanged);
        Ok(())
    })
}

/// See `MobileCore::set_sync_url` (10).
pub fn set_sync_url(ctx: &Arc<Ctx>, url: Option<String>) -> Completion<()> {
    let url = url.map(Zeroizing::new);
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        set_service_url(&c, Service::Sync, url.as_deref().map(String::as_str))?;
        // Theme sync rounds use the URL without its credential (10).
        let base = inner(&c).settings.ok().and_then(|s| s.sync_url.clone());
        crate::sync::set_service_url(&c, base)?;
        c.broadcast(&Signal::SettingsChanged);
        Ok(())
    })
}

/// See `MobileCore::themes`: the bundled themes, then the synced ones in
/// `<state>/mobile/themes/` (`<name>.toml`, written by the sync module).
pub fn themes(ctx: &Arc<Ctx>) -> Vec<ThemeInfo> {
    let mut out: Vec<ThemeInfo> = hermitty_theme::bundled()
        .iter()
        .map(|b| ThemeInfo {
            name: b.name.to_owned(),
            source: ThemeSource::Bundled,
        })
        .collect();
    let dir = state_root(ctx).join("mobile").join("themes");
    if files::check_dir(&dir, owner(ctx)).is_ok()
        && let Ok(rd) = std::fs::read_dir(&dir)
    {
        let mut synced: Vec<String> = rd
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| {
                let n = e.file_name().into_string().ok()?;
                let stem = n.strip_suffix(".toml")?.to_owned();
                model::is_label(&stem).then_some(stem)
            })
            .collect();
        synced.sort();
        out.extend(synced.into_iter().map(|name| ThemeInfo {
            name,
            source: ThemeSource::Synced,
        }));
    }
    out
}

/// See `MobileCore::diagnostics`: versions, counts and file states; no
/// host names, addresses, keys, ids, URLs or session names (5.8).
pub fn diagnostics(ctx: &Arc<Ctx>) -> String {
    let hardware = match device_hardware(ctx) {
        HardwareLevel::StrongBox => "strongbox",
        HardwareLevel::Tee => "tee",
        HardwareLevel::SecureEnclave => "secure enclave",
        HardwareLevel::Software => "software",
    };
    let platform = match ctx.config.platform {
        crate::api::MobilePlatform::Android => "android",
        crate::api::MobilePlatform::Ios => "ios",
    };
    let now = ctx.clock.now_ms();
    let i = inner(ctx);
    let sums: Vec<HostSummary> = i.known.iter().map(|d| summary(&i, d)).collect();
    let count = |f: &dyn Fn(&HostSummary) -> bool| sums.iter().filter(|h| f(h)).count();
    let s = i.settings.ok();
    let yes = |b: bool| if b { "yes" } else { "no" };
    let mut out = String::new();
    out.push_str(&format!(
        "{} core {}, app {}, {platform}\n",
        hermitty_brand::PRODUCT_NAME,
        env!("CARGO_PKG_VERSION"),
        hermitty_session_proto::text::sanitize(&ctx.config.app_version, 32),
    ));
    out.push_str(&format!("device key: {hardware}\n"));
    out.push_str(&format!(
        "hosts: {} (direct {}, hosted {}, read only {}, admin {}, key changed {}, rotating {})\n",
        sums.len(),
        count(&|h| !h.endpoints.is_empty()),
        count(&|h| h.hosted),
        count(&|h| h.role == DeviceRole::ReadOnly),
        count(&|h| h.role == DeviceRole::Admin),
        count(&|h| h.key_changed),
        count(&|h| h.rotating),
    ));
    out.push_str(&format!(
        "hosted tickets: {} stored, {} due within 12 h, {} expired\n",
        sums.iter()
            .filter(|h| h.ticket_expires_ms.is_some())
            .count(),
        count(&|h| h
            .ticket_expires_ms
            .is_some_and(|x| x > now && x - now < RENEW_SCHEDULED_MS)),
        count(&|h| h.ticket_expires_ms.is_some_and(|x| x <= now)),
    ));
    out.push_str(&format!(
        "state files: daemons.json {}, {HOSTS_FILE} {}, {SETTINGS_FILE} {}, {LAST_VIEW_FILE} {}\n",
        if i.known_damaged.is_some() {
            "refused"
        } else {
            "ok"
        },
        i.hosts.status(|_| true),
        i.settings.status(|_| true),
        i.last_view.status(Option::is_some),
    ));
    out.push_str(&format!(
        "settings: relay {}, theme sync URL {}, notifications {}, app lock {}, secure screen {}\n",
        yes(s.is_some_and(|s| s.relay_url.is_some())),
        yes(s.is_some_and(|s| s.sync_url.is_some())),
        yes(s.is_some_and(|s| s.push_enabled)),
        yes(s.is_some_and(|s| s.app_lock)),
        yes(s.is_none_or(|s| s.secure_screen)),
    ));
    out
}

// ----------------------------------------------------------------- renewal

/// One renewal pass over the hosts with a hosted route whose ticket
/// expires within `window_ms` (20 s for the whole pass, 7.4). An expired
/// ticket is renewed over a direct route when the host has one; without,
/// it counts as expired and the shell hears `TicketExpired`.
fn renew_due(ctx: &Arc<Ctx>, window_ms: u64) -> RenewReport {
    let run_deadline = Instant::now() + RENEW_RUN_BUDGET;
    let now = ctx.clock.now_ms();
    let a = ops(ctx);
    let candidates: Vec<(KeyId, bool, RoutePref)> = {
        let i = inner(ctx);
        i.known
            .iter()
            .filter(|d| d.broker.is_some())
            .filter_map(|d| {
                let id = d.key.key_id();
                let s = summary(&i, d);
                (!s.key_changed).then_some((id, !d.endpoints.is_empty(), s.route_pref))
            })
            .collect()
    };
    let mut report = RenewReport::default();
    let mut changed = false;
    for (id, direct, pref) in candidates {
        let hex = id.hex();
        let expiry = a.ticket_expiry(ctx, &id);
        let expired = expiry.is_none_or(|x| x <= now);
        if expiry.is_some_and(|x| x > now && x - now >= window_ms) {
            continue;
        }
        if expired && (!direct || pref == RoutePref::HostedOnly) {
            report.expired += 1;
            ctx.events.on_host_alert(hex, HostAlert::TicketExpired);
            continue;
        }
        let left = run_deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            report.failed += 1;
            continue;
        }
        let pref = if expired { RoutePref::DirectOnly } else { pref };
        match a.renew(
            ctx,
            &id,
            route_pref(pref),
            Instant::now() + left.min(RENEW_HOST_BUDGET),
            now,
            window_ms,
        ) {
            Ok(true) => {
                report.renewed += 1;
                changed = true;
            }
            Ok(false) => {}
            Err(AgentError::KeyChanged) => {
                report.failed += 1;
                changed = true;
                if modify_hosts(ctx, |f| {
                    f.entry(&hex, false).key_changed_ms = Some(now);
                })
                .is_err()
                {
                    log(ctx, LogLevel::Warn, "the key change mark was not saved");
                }
                ctx.events.on_host_alert(hex, HostAlert::KeyChanged);
            }
            Err(_) => {
                report.failed += 1;
                match expiry {
                    Some(x) if x > now => ctx
                        .events
                        .on_host_alert(hex, HostAlert::TicketExpiring { expires_ms: x }),
                    _ => ctx.events.on_host_alert(hex, HostAlert::TicketExpired),
                }
            }
        }
    }
    if changed {
        refresh_tickets(ctx);
        ctx.events.on_hosts_changed();
    }
    report
}

/// See `MobileCore::renew_tickets`: the platform's scheduled job (7.4):
/// connects only to hosts whose ticket expires within 12 h.
pub fn renew_tickets(ctx: &Arc<Ctx>) -> Completion<RenewReport> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        reload(&c);
        let r = renew_due(&c, RENEW_SCHEDULED_MS);
        // A renewal connection may have found a promoted rotation.
        c.flush_rekeys();
        Ok(r)
    })
}
