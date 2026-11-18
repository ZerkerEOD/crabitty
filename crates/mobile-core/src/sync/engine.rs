//! Joining, the read-only round and leaving (mobile spec 10; Phase 6 spec
//! 11). Everything here runs on a pool thread under the module's round
//! lock; nothing here ever uploads, deletes on the server or writes a
//! conflict copy: the only requests are `GET`s (the blob list, blobs, and
//! the join mailbox, which the server deletes on reading).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hermitty_crypto::sha256;
use hermitty_crypto::zeroize::Zeroizing;
use hermitty_grant::{Service, ServiceUrl};
use hermitty_mobile_net::{ExchangePolicy, HttpsExchange, PlatformVerifier};
use hermitty_relay_client::{Exchange, RelayUrl, Sequencer};
use hermitty_sync::{
    Logical, MAX_THEME_FILES, ServerCode, SyncClient, SyncError, SyncKey, SyncState, blob_id,
    open_blob,
};

use super::config::{self, ThemeTable};
use super::files::{self, FileSeqStore, ModuleState};
use crate::api::ctx::Ctx;
use crate::api::{CoreError, SyncInfo};

/// The key-store service of `K_sync` (6.2: `<APP_ID>.sync`).
pub(crate) fn key_service() -> String {
    format!("{}.sync", hermitty_brand::APP_ID)
}

/// The key-store name of the `K_sync` of `epoch` (`k-<epoch>`).
pub(crate) fn key_name(epoch: u32) -> String {
    format!("k-{epoch}")
}

/// The sync path's body cap (7.6: 1,048,605 bytes).
const MAX_SYNC_BODY: usize = (1 << 20) + 29;
/// The exchange's deadline (7.6).
const DEADLINE: Duration = Duration::from_secs(15);
/// Longest logical name inside a blob (the desktop's framing).
const MAX_NAME: usize = 1024;
/// The plaintext framing's version byte (Phase 6 spec 11.1, J3).
const FRAME_V1: u8 = 0x01;

/// Where this module's files live.
pub(crate) struct Paths {
    pub sync_json: PathBuf,
    pub seq: PathBuf,
    pub module: PathBuf,
    pub themes: PathBuf,
}

impl Paths {
    pub(crate) fn of(ctx: &Ctx) -> Self {
        let state = Path::new(&ctx.config.state_dir);
        Self {
            sync_json: state.join("device").join("sync.json"),
            seq: state.join("device").join("sync-seq.json"),
            module: state.join("mobile").join("theme-sync.json"),
            themes: state.join("mobile").join("themes"),
        }
    }
}

/// The relay client's clock over the core's (tests move it by hand).
struct CoreClock {
    clock: Arc<dyn crate::api::rt::Clock>,
    base: std::time::Instant,
}

impl hermitty_relay_client::Clock for CoreClock {
    fn wall_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn mono_ms(&self) -> u64 {
        u64::try_from(
            self.clock
                .now()
                .saturating_duration_since(self.base)
                .as_millis(),
        )
        .unwrap_or(u64::MAX)
    }
}

/// Splits a blob plaintext (`0x01 ‖ name length (u16 BE) ‖ logical name ‖
/// file bytes`, the desktop agent's framing) and checks that the name
/// hashes to the blob's id under `k`, so a blob cannot be moved to another
/// name.
pub(crate) fn unframe(
    k: &SyncKey,
    id: &[u8; 16],
    plain: &[u8],
) -> Result<(Logical, Vec<u8>), &'static str> {
    const BAD: &str = "a blob with a damaged name";
    if plain.len() < 3 || plain[0] != FRAME_V1 {
        return Err(BAD);
    }
    let n = usize::from(u16::from_be_bytes([plain[1], plain[2]]));
    if n == 0 || n > MAX_NAME || plain.len() < 3 + n {
        return Err(BAD);
    }
    let name = std::str::from_utf8(&plain[3..3 + n]).map_err(|_| BAD)?;
    if &blob_id(k, name) != id {
        return Err("a blob whose name does not match its id");
    }
    let l = Logical::parse(name).map_err(|_| BAD)?;
    let content = plain[3 + n..].to_vec();
    l.check_len(content.len() as u64)
        .map_err(|_| "a synced file over its size cap")?;
    Ok((l, content))
}

/// The fixed text of a failed round or join (8.2: never a server's words).
pub(crate) fn describe(e: &SyncError) -> CoreError {
    match e {
        SyncError::Rollback { .. } => CoreError::Refused {
            detail: "The sync service offered older settings than this phone has seen (refused)"
                .into(),
        },
        SyncError::Server { code, .. } => match code {
            ServerCode::Unauthorized | ServerCode::Forbidden => CoreError::Refused {
                detail: "The sync service refused this phone".into(),
            },
            ServerCode::Stale => CoreError::Refused {
                detail: "The sync service refused this phone's clock: check the time".into(),
            },
            ServerCode::Limited => CoreError::Limited {
                detail: "The sync service is busy: try again later".into(),
            },
            ServerCode::NotFound => CoreError::Expired {
                detail: "The join code is no longer waiting (expired or already used)".into(),
            },
            _ => CoreError::Refused {
                detail: "The sync service answered with an error".into(),
            },
        },
        SyncError::Service(_) => CoreError::Unreachable {
            detail: "The sync service could not be reached".into(),
        },
        SyncError::Invalid(_) | SyncError::Conflict(_) => CoreError::Refused {
            detail: "The sync service answered something this phone cannot read".into(),
        },
        SyncError::Refused(_) | SyncError::Io(_) | SyncError::NotBuilt => CoreError::Storage {
            detail: "The theme sync state could not be read or written".into(),
        },
    }
}

fn storage(m: impl Into<String>) -> CoreError {
    CoreError::Storage { detail: m.into() }
}

/// This module's files and key, as loaded.
pub(crate) struct Loaded {
    pub key: Option<SyncKey>,
    pub sync: Option<SyncState>,
    pub module: ModuleState,
}

/// Loads `sync.json`, `K_sync` and `theme-sync.json`.
pub(crate) fn load(ctx: &Ctx, p: &Paths) -> Result<Loaded, CoreError> {
    let module = ModuleState::load(&p.module)
        .map_err(storage)?
        .unwrap_or_else(ModuleState::fresh);
    let sync = SyncState::load_opt(&p.sync_json)
        .map_err(|_| storage("The theme sync state is damaged (leave and join again)"))?;
    let key = match &sync {
        None => None,
        Some(st) => {
            let raw = ctx
                .keys
                .get(&key_service(), &key_name(st.epoch))
                .map_err(|e| CoreError::platform(e.to_string()))?;
            match raw {
                Some(b) if b.len() == 32 => {
                    let mut k = Zeroizing::new([0u8; 32]);
                    k.copy_from_slice(&b);
                    let k = SyncKey::new(*k, st.epoch, st.ns);
                    st.matches_key(&k).then_some(k)
                }
                _ => None,
            }
        }
    };
    Ok(Loaded { key, sync, module })
}

/// The status of what is loaded.
pub(crate) fn info(l: &Loaded) -> SyncInfo {
    SyncInfo {
        joined: l.key.is_some(),
        last_round_ms: l.module.last_round_ms,
        themes: u32::try_from(l.module.themes.len()).unwrap_or(u32::MAX),
        error: l.module.error.clone(),
    }
}

/// Takes `k` as this phone's key: the key goes to the key store, a fresh
/// `sync.json` is written, the previous key's entry is removed. `url`
/// replaces the sync service URL when given.
pub(crate) fn adopt(
    ctx: &Ctx,
    p: &Paths,
    k: SyncKey,
    url: Option<String>,
) -> Result<Loaded, CoreError> {
    let old = load(ctx, p).ok();
    ctx.keys
        .put(&key_service(), &key_name(k.epoch), k.key())
        .map_err(|e| CoreError::platform(e.to_string()))?;
    if let Some(o) = old.as_ref().and_then(|o| o.sync.as_ref())
        && o.epoch != k.epoch
    {
        let _ = ctx.keys.delete(&key_service(), &key_name(o.epoch));
    }
    let st = SyncState::for_key(&k);
    st.save(&p.sync_json)
        .map_err(|_| storage("The theme sync state could not be written"))?;
    let mut module = old.map(|o| o.module).unwrap_or_else(ModuleState::fresh);
    if url.is_some() {
        module.url = url;
    }
    module.error = None;
    module.save(&p.module).map_err(storage)?;
    Ok(Loaded {
        key: Some(k),
        sync: Some(st),
        module,
    })
}

/// The exchange to the sync service: the platform-verified HTTPS exchange
/// (MNET), or a test's.
fn exchange(ctx: &Ctx, url: &ServiceUrl) -> Result<Arc<dyn Exchange>, CoreError> {
    if let Some(e) = ctx.sync.test_exchange() {
        return Ok(e);
    }
    let origin = RelayUrl::parse(&url.origin()).map_err(|_| CoreError::Invalid {
        detail: "The sync service URL is not valid".into(),
    })?;
    Ok(Arc::new(HttpsExchange::pinned(
        &origin,
        PlatformVerifier::new(Arc::clone(&ctx.trust)),
        ExchangePolicy {
            allow_http_private: false,
            max_body: MAX_SYNC_BODY,
            deadline: DEADLINE,
        },
    )))
}

/// A client for `url`, with the device's sync grant when a sync
/// credential is stored for the configured sync URL (the `static` and
/// `remote` authorizers; without one, the `none` authorizer's requests).
pub(crate) fn client(
    ctx: &Ctx,
    p: &Paths,
    url: &str,
    seq: &Arc<Sequencer>,
) -> Result<SyncClient, CoreError> {
    let _ = p;
    let url = ServiceUrl::parse(url, Service::Sync).map_err(|_| CoreError::Invalid {
        detail: "The sync service URL is not valid".into(),
    })?;
    let ex = exchange(ctx, &url)?;
    let signer = ctx.signer.signer()?;
    let grant = crate::hosts::service_grant(ctx, Service::Sync, &url.origin(), &*ex);
    Ok(
        SyncClient::new(ex, url, signer, grant, Arc::clone(seq)).with_clock(Arc::new(CoreClock {
            clock: Arc::clone(&ctx.clock),
            base: ctx.clock.now(),
        })),
    )
}

/// The process's sequencer for sync requests, over `sync-seq.json`.
pub(crate) fn sequencer(p: &Paths) -> Sequencer {
    Sequencer::new(Box::new(FileSeqStore::new(p.seq.clone())))
}

/// What a round did.
#[derive(Debug, Default)]
pub(crate) struct Round {
    /// Theme files written or replaced.
    pub written: usize,
    /// Theme files removed (gone on the server).
    pub removed: usize,
    /// Blobs skipped (could not be opened, not a theme, damaged).
    pub skipped: usize,
}

/// Whether a theme file name is one this phone writes: a `.toml` file of
/// the user's themes directory that parses as a theme.
fn theme_file(name: &str, content: &[u8]) -> bool {
    name.ends_with(".toml")
        && content.len() <= hermitty_theme::MAX_THEME_BYTES
        && std::str::from_utf8(content)
            .ok()
            .is_some_and(|t| hermitty_theme::parse(t).is_ok())
}

/// One read-only round (10): list the namespace, fetch the blobs that are
/// new or changed, write theme files and read the `config` blob's theme
/// table; theme files no longer on the server are removed. `still_current`
/// is checked before anything is written (a `leave` meanwhile wins).
pub(crate) fn round(
    ctx: &Ctx,
    p: &Paths,
    seq: &Arc<Sequencer>,
    still_current: &dyn Fn() -> bool,
) -> Result<(Loaded, Round), CoreError> {
    let mut l = load(ctx, p)?;
    let (Some(k), Some(st)) = (l.key.as_ref(), l.sync.as_mut()) else {
        return Err(CoreError::Invalid {
            detail: "Theme sync is not joined".into(),
        });
    };
    let Some(url) = l.module.url.clone() else {
        return Err(CoreError::Invalid {
            detail: "Set the sync service URL first".into(),
        });
    };
    let c = client(ctx, p, &url, seq)?;
    for b in &st.blobs {
        c.note_seen(&st.ns, &b.id, b.version);
    }
    let list = c.list(&k.ns).map_err(|e| describe(&e))?;
    let mut report = Round::default();
    let mut live: BTreeSet<String> = BTreeSet::new();
    let mut table: Option<ThemeTable> = None;
    let mut config_live = false;
    let mut writes: Vec<(String, Vec<u8>)> = Vec::new();
    for b in &list {
        // Unchanged since the last round: nothing to fetch.
        if let Some(r) = st.record_by_id(&b.id)
            && r.version == b.version
            && r.applied.is_some()
        {
            match Logical::parse(&r.logical) {
                Ok(Logical::Theme(n)) if l.module.themes.contains(&n) => {
                    live.insert(n);
                    continue;
                }
                Ok(Logical::Config) => {
                    config_live = true;
                    continue;
                }
                Ok(Logical::Plugin { .. }) => continue,
                _ => {}
            }
        }
        let (blob, v) = match c.get(&k.ns, &b.id) {
            Ok(x) => x,
            Err(e) if e.is_not_found() => continue, // deleted meanwhile
            Err(e) => return Err(describe(&e)),
        };
        let Ok(plain) = open_blob(k, &b.id, v, &blob) else {
            report.skipped += 1;
            continue;
        };
        let Ok((logical, content)) = unframe(k, &b.id, &plain) else {
            report.skipped += 1;
            continue;
        };
        let name = logical.to_string();
        match &logical {
            Logical::Theme(n) => {
                if !theme_file(n, &content) || live.len() >= MAX_THEME_FILES {
                    report.skipped += 1;
                    continue;
                }
                live.insert(n.clone());
                writes.push((n.clone(), content.clone()));
            }
            Logical::Config => {
                config_live = true;
                table = Some(
                    std::str::from_utf8(&content)
                        .map(config::read)
                        .unwrap_or_default(),
                );
            }
            // Plugin files belong to the desktop's plugins.
            Logical::Plugin { .. } => {}
        }
        if let Ok(r) = st.record_mut(k, &name) {
            r.version = v;
            r.applied = Some(sha256(&content));
        }
    }
    if !still_current() {
        return Err(CoreError::Invalid {
            detail: "Theme sync was left".into(),
        });
    }
    files::ensure_dir(&p.themes).map_err(|_| storage("The themes folder could not be made"))?;
    for (n, content) in &writes {
        files::write_atomic(&p.themes.join(n), content)
            .map_err(|_| storage("A synced theme could not be written"))?;
        report.written += 1;
    }
    for old in &l.module.themes {
        if !live.contains(old) {
            let _ = files::remove(&p.themes.join(old));
            report.removed += 1;
        }
    }
    // Records of blobs no longer live are dropped (their floors with
    // them: a deleted blob comes back only at a higher version anyway).
    let listed: BTreeSet<[u8; 16]> = list.iter().map(|b| b.id).collect();
    st.blobs.retain(|r| listed.contains(&r.id));
    st.save(&p.sync_json)
        .map_err(|_| storage("The theme sync state could not be written"))?;
    if let Some(t) = table {
        l.module.theme = t.theme;
        l.module.theme_light = t.light;
        l.module.font_size = t.font_size;
    } else if !config_live {
        l.module.theme = None;
        l.module.theme_light = None;
        l.module.font_size = None;
    }
    l.module.themes = live.into_iter().collect();
    l.module.last_round_ms = Some(ctx.clock.now_ms());
    l.module.error = None;
    l.module.save(&p.module).map_err(storage)?;
    Ok((l, report))
}

/// Records a failed round's text in `theme-sync.json` (best effort).
pub(crate) fn record_error(ctx: &Ctx, p: &Paths, e: &CoreError) -> Option<Loaded> {
    let mut l = load(ctx, p).ok()?;
    if l.key.is_none() {
        return Some(l);
    }
    l.module.error = Some(e.to_string());
    let _ = l.module.save(&p.module);
    Some(l)
}

/// Forgets everything theme sync kept: `K_sync` (every epoch), `sync.json`,
/// `theme-sync.json` and the synced themes (10: "Leave"). The seq file
/// stays: the server remembers this device key's counter.
pub(crate) fn leave(ctx: &Ctx, p: &Paths) -> Result<(), CoreError> {
    let module = ModuleState::load(&p.module).ok().flatten();
    if let Ok(Some(st)) = SyncState::load_opt(&p.sync_json) {
        let _ = ctx.keys.delete(&key_service(), &key_name(st.epoch));
    }
    ctx.keychain
        .purge(&key_service())
        .map_err(|e| CoreError::platform(e.to_string()))?;
    files::remove(&p.sync_json).map_err(|_| storage("sync.json could not be removed"))?;
    if let Some(m) = &module {
        for t in &m.themes {
            let _ = files::remove(&p.themes.join(t));
        }
    }
    files::remove(&p.module).map_err(|_| storage("theme-sync.json could not be removed"))?;
    Ok(())
}
