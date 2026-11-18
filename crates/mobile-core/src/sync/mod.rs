//! Theme sync join and read-only rounds (MSYNC; mobile spec 10, Phase 6
//! spec 11).
//!
//! The phone joins the user's sync namespace at pairing
//! ([`join_from_pairing`], the wrap the device agent fetched with
//! `JoinFetch`) or with a re-join URI ([`sync_join`], the wrap taken from
//! the sync server's mailbox), keeps `K_sync` in the key store and
//! `sync.json` (the rollback floors), and only reads: `theme:*` blobs into
//! `<state>/mobile/themes/` and the theme and font size of the `config`
//! blob. It never uploads, never deletes on the server and never writes a
//! conflict copy. Rounds run on the pool, one at a time: on foreground at
//! most every 10 minutes and on "Sync now". "Leave" forgets the key, the
//! state and the synced themes.
//!
//! The sync service URL: the re-join URI carries it (`m`); a join at
//! pairing has none, so [`set_service_url`] (for the settings' sync URL)
//! must give it before a round can run. Requests carry the device's sync
//! grant when a sync credential is stored for the configured sync URL
//! (`crate::hosts::service_grant`: held in the key store, renewed with an
//! hour left); without one the `none` authorizer's requests go out
//! grantless.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use hermitty_device_agent::JoinMaterial;
use hermitty_relay_client::{Exchange, Sequencer};
use hermitty_sync::SyncKey;

use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{CoreError, SyncInfo};

mod config;
mod engine;
mod files;

// Against a loopback Go sync server (its key file is written 0600: Unix).
#[cfg(all(test, unix))]
mod go_tests;
#[cfg(test)]
mod tests;

use engine::Paths;

/// Foreground rounds run at most this often (10).
pub const ROUND_EVERY: Duration = Duration::from_secs(600);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The module's state in [`Ctx`] (MSYNC's own type).
#[derive(Default)]
pub struct State {
    /// The status last computed (`sync_info` answers from it).
    info: Mutex<Option<SyncInfo>>,
    /// Held for a whole join or round (one at a time).
    round: Mutex<()>,
    /// Bumped by every leave: work started before it writes nothing.
    generation: AtomicU64,
    /// When the last automatic round started (monotonic).
    last_auto: Mutex<Option<Instant>>,
    seq: OnceLock<Arc<Sequencer>>,
    /// A test's exchange in place of the HTTPS one.
    exchange: Mutex<Option<Arc<dyn Exchange>>>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("info", &*lock(&self.info))
            .finish_non_exhaustive()
    }
}

impl State {
    /// The exchange tests set.
    pub(crate) fn test_exchange(&self) -> Option<Arc<dyn Exchange>> {
        lock(&self.exchange).clone()
    }

    /// Replaces the HTTPS exchange (tests: the in-process fake server or a
    /// loopback Go server).
    #[cfg(test)]
    pub(crate) fn set_test_exchange(&self, e: Option<Arc<dyn Exchange>>) {
        *lock(&self.exchange) = e;
    }

    fn sequencer(&self, p: &Paths) -> Arc<Sequencer> {
        Arc::clone(self.seq.get_or_init(|| Arc::new(engine::sequencer(p))))
    }
}

/// Stores and announces `info`.
fn publish(ctx: &Ctx, info: SyncInfo) -> SyncInfo {
    *lock(&ctx.sync.info) = Some(info.clone());
    ctx.events.on_sync(info.clone());
    info
}

/// A round under the round lock; records and announces the outcome.
fn run_round(ctx: &Arc<Ctx>) -> Result<SyncInfo, CoreError> {
    let _g = lock(&ctx.sync.round);
    let p = Paths::of(ctx);
    let generation = ctx.sync.generation.load(Ordering::SeqCst);
    let current = || ctx.sync.generation.load(Ordering::SeqCst) == generation;
    let seq = ctx.sync.sequencer(&p);
    match engine::round(ctx, &p, &seq, &current) {
        Ok((l, _)) => {
            if !current() {
                // Left while the round wrote: forget again.
                let _ = engine::leave(ctx, &p);
                return Ok(publish(ctx, SyncInfo::default()));
            }
            Ok(publish(ctx, engine::info(&l)))
        }
        Err(e) => {
            if current()
                && let Some(l) = engine::record_error(ctx, &p, &e)
            {
                publish(ctx, engine::info(&l));
            }
            Err(e)
        }
    }
}

/// Starts a round on the pool unless one is running (fire and forget).
fn spawn_round(ctx: &Arc<Ctx>) {
    let c = Arc::clone(ctx);
    let _ = ctx.pool.spawn(move || {
        let _ = run_round(&c);
    });
}

/// Every [`Signal`]: `Foreground` starts a round when one is due (at most
/// every 10 minutes); `EverythingForgotten` leaves.
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    match s {
        Signal::Foreground => {
            let info = sync_info(ctx);
            if !info.joined {
                return;
            }
            let now = ctx.clock.now();
            {
                let mut last = lock(&ctx.sync.last_auto);
                if last.is_some_and(|t| now.saturating_duration_since(t) < ROUND_EVERY) {
                    return;
                }
                *last = Some(now);
            }
            spawn_round(ctx);
        }
        Signal::EverythingForgotten => {
            let _ = sync_leave(ctx);
        }
        _ => {}
    }
}

/// Joins with the material a pairing fetched (`JoinFetch`, 10); starts a
/// round when the sync service URL is known.
#[allow(dead_code)] // W0 seam: MHOSTS calls it
pub fn join_from_pairing(ctx: &Arc<Ctx>, material: JoinMaterial) -> Result<SyncInfo, CoreError> {
    let j: [u8; 32] = material
        .j
        .as_bytes()
        .try_into()
        .map_err(|_| CoreError::Invalid {
            detail: "The join secret is not valid".into(),
        })?;
    let j = hermitty_crypto::zeroize::Zeroizing::new(j);
    let (ns, epoch, k) =
        hermitty_pairing::join_unwrap(&j, &material.inv_id, material.wrap.expose()).ok_or(
            CoreError::Invalid {
                detail: "The join code does not open with this invitation".into(),
            },
        )?;
    let l = {
        let _g = lock(&ctx.sync.round);
        ctx.sync.generation.fetch_add(1, Ordering::SeqCst);
        engine::adopt(ctx, &Paths::of(ctx), SyncKey::new(*k, epoch, ns), None)?
    };
    let has_url = l.module.url.is_some();
    let info = publish(ctx, engine::info(&l));
    if has_url {
        spawn_round(ctx);
    }
    Ok(info)
}

/// Sets or clears the sync service URL rounds use (the settings' sync URL,
/// 10; without credential). Not part of W0's seams: see the module notes.
#[allow(dead_code)] // for MHOSTS's `set_sync_url` (integration)
pub(crate) fn set_service_url(ctx: &Arc<Ctx>, url: Option<String>) -> Result<(), CoreError> {
    let url = match url {
        Some(u) => Some(
            hermitty_grant::ServiceUrl::parse(&u, hermitty_grant::Service::Sync)
                .map_err(|_| CoreError::Invalid {
                    detail: "The sync service URL is not valid".into(),
                })?
                .base(),
        ),
        None => None,
    };
    let _g = lock(&ctx.sync.round);
    let p = Paths::of(ctx);
    let mut l = engine::load(ctx, &p)?;
    if l.key.is_none() && url.is_none() {
        return Ok(());
    }
    l.module.url = url;
    l.module
        .save(&p.module)
        .map_err(|m| CoreError::Storage { detail: m })?;
    Ok(())
}

/// See `MobileCore::sync_join`: takes the wrap from the sync server's
/// mailbox (once; the server deletes it), adopts the key and runs a first
/// round. A round that fails leaves the phone joined, with the error in
/// the status.
pub fn sync_join(ctx: &Arc<Ctx>, uri: String) -> Completion<SyncInfo> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let u = hermitty_pairing::JoinUri::parse(uri.trim()).map_err(|_| CoreError::Invalid {
            detail: "This is not a theme sync join code".into(),
        })?;
        if u.expires_ms <= c.clock.now_ms() {
            return Err(CoreError::Expired {
                detail: "The join code has expired".into(),
            });
        }
        let base = hermitty_grant::ServiceUrl::parse(&u.sync_url, hermitty_grant::Service::Sync)
            .map_err(|_| CoreError::Invalid {
                detail: "The join code's sync service URL is not valid".into(),
            })?
            .base();
        {
            let _g = lock(&c.sync.round);
            let p = Paths::of(&c);
            let seq = c.sync.sequencer(&p);
            let client = engine::client(&c, &p, &base, &seq)?;
            let wrap = client
                .mailbox_take(&u.mailbox_id)
                .map_err(|e| engine::describe(&e))?
                .ok_or(CoreError::Expired {
                    detail: "The join code is no longer waiting (expired or already used)".into(),
                })?;
            let j: [u8; 32] = u
                .join
                .as_bytes()
                .try_into()
                .map_err(|_| CoreError::Invalid {
                    detail: "The join secret is not valid".into(),
                })?;
            let j = hermitty_crypto::zeroize::Zeroizing::new(j);
            let (ns, epoch, k) = hermitty_pairing::join_unwrap(&j, &u.mailbox_id, &wrap).ok_or(
                CoreError::Invalid {
                    detail: "The join code does not open the waiting key".into(),
                },
            )?;
            c.sync.generation.fetch_add(1, Ordering::SeqCst);
            let l = engine::adopt(&c, &p, SyncKey::new(*k, epoch, ns), Some(base))?;
            publish(&c, engine::info(&l));
        }
        *lock(&c.sync.last_auto) = Some(c.clock.now());
        match run_round(&c) {
            Ok(i) => Ok(i),
            Err(_) => Ok(sync_info(&c)),
        }
    })
}

/// See `MobileCore::sync_info` (from memory after the first call).
pub fn sync_info(ctx: &Arc<Ctx>) -> SyncInfo {
    if let Some(i) = lock(&ctx.sync.info).clone() {
        return i;
    }
    let info = match engine::load(ctx, &Paths::of(ctx)) {
        Ok(l) => engine::info(&l),
        Err(e) => SyncInfo {
            joined: false,
            last_round_ms: None,
            themes: 0,
            error: Some(e.to_string()),
        },
    };
    *lock(&ctx.sync.info) = Some(info.clone());
    info
}

/// See `MobileCore::sync_now`.
pub fn sync_now(ctx: &Arc<Ctx>) -> Completion<SyncInfo> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        *lock(&c.sync.last_auto) = Some(c.clock.now());
        run_round(&c)
    })
}

/// See `MobileCore::sync_leave`: forgets `K_sync`, `sync.json`, the
/// module's state and the synced themes. A round running now writes
/// nothing more (and forgets again if it already wrote).
pub fn sync_leave(ctx: &Arc<Ctx>) -> Result<(), CoreError> {
    ctx.sync.generation.fetch_add(1, Ordering::SeqCst);
    let r = engine::leave(ctx, &Paths::of(ctx));
    publish(ctx, SyncInfo::default());
    r
}
