//! One device's sync state and the operations on it: a round (11.5), the
//! rotation (11.3), the join material and adopting a key (11.3). Pure of
//! threads: [`super::SyncService`] holds one [`Engine`] behind a mutex, so
//! a round from the timer and one from `sync now` never overlap.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_crypto::{KeySigner, KeyStore, sha256};
use hermitty_grant::{Service, ServiceUrl};
use hermitty_relay_client::{Clock, RelayUrl, Sequencer};
use hermitty_sync::{
    Applied, FileSet as _, Logical, MAX_PLAINTEXT, Plan, Resolution, ServerCode, SyncClient,
    SyncError, SyncKey, SyncState, blob_id, open_blob, plan, resolve_fetched, seal_blob,
};

use super::files::{ConfigFiles, is_theme_file};
use super::{Renewal, SyncGrants};
use crate::relay::exchange::Exchanges;

/// The state file inside `<state>/device`.
pub const STATE_FILE: &str = "sync.json";
/// A request's time limit.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Attempts per blob in one round (a lost compare-and-swap fetches and
/// tries again).
const ATTEMPTS: usize = 4;
/// Longest logical name framed into a plaintext.
const MAX_NAME: usize = 1024;
/// The plaintext framing's version byte.
const FRAME_V1: u8 = 0x01;

/// Told of each conflict copy: the logical name and the copy's path.
pub type ConflictFn = Arc<dyn Fn(&str, &std::path::Path) + Send + Sync>;
/// A key's parts: namespace id, epoch, `K_sync`.
pub type KeyParts = ([u8; 16], u32, Zeroizing<[u8; 32]>);

/// The key-store service of `K_sync` (spec 4.1: `<APP_ID>.sync`).
#[must_use]
pub fn key_service() -> String {
    format!("{}.sync", hermitty_brand::APP_ID)
}

/// The key-store name of the `K_sync` of `epoch` (`k-<epoch>`).
#[must_use]
pub fn key_name(epoch: u32) -> String {
    format!("k-{epoch}")
}

/// A blob's plaintext: `0x01 ‖ name length (u16 BE) ‖ logical name ‖ file
/// bytes`. The name travels sealed inside the blob so a device learns the
/// names of blobs another device created (a new theme file) from the blob
/// itself; the server still sees only the HMAC id (11.1). On opening, the
/// name must hash to the blob's id under `K_sync`, so a blob cannot be
/// moved to another name.
pub fn frame(logical: &str, content: &[u8]) -> Result<Vec<u8>, String> {
    let n = logical.len();
    if n == 0 || n > MAX_NAME {
        return Err("logical name length".into());
    }
    let mut out = Vec::with_capacity(3 + n + content.len());
    out.push(FRAME_V1);
    out.extend_from_slice(&u16::try_from(n).unwrap_or(u16::MAX).to_be_bytes());
    out.extend_from_slice(logical.as_bytes());
    out.extend_from_slice(content);
    if out.len() > MAX_PLAINTEXT {
        return Err(format!("{logical}: larger than a sync blob can carry"));
    }
    Ok(out)
}

/// Splits a plaintext made by [`frame`] and checks its name against the
/// blob id under `k`.
pub fn unframe(k: &SyncKey, id: &[u8; 16], plain: &[u8]) -> Result<(Logical, Vec<u8>), String> {
    let bad = || "a blob with a damaged name (ignored)".to_owned();
    if plain.len() < 3 || plain[0] != FRAME_V1 {
        return Err(bad());
    }
    let n = usize::from(u16::from_be_bytes([plain[1], plain[2]]));
    if n == 0 || n > MAX_NAME || plain.len() < 3 + n {
        return Err(bad());
    }
    let name = std::str::from_utf8(&plain[3..3 + n]).map_err(|_| bad())?;
    if &blob_id(k, name) != id {
        return Err("a blob whose name does not match its id (ignored)".into());
    }
    let l = Logical::parse(name).map_err(|_| bad())?;
    let content = plain[3 + n..].to_vec();
    l.check_len(content.len() as u64)
        .map_err(|_| format!("{l}: the remote file is over its size cap (ignored)"))?;
    Ok((l, content))
}

/// The settings the agent reads from the configuration.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// `sync.enabled`.
    pub enabled: bool,
    /// `sync.interval`.
    pub interval: Duration,
    /// `services.sync`, parsed.
    pub url: Option<ServiceUrl>,
    /// Why `services.sync` did not parse.
    pub url_error: Option<String>,
}

impl Settings {
    /// From a loaded configuration.
    #[must_use]
    pub fn of(c: &hermitty_config::Config) -> Self {
        let raw = c.services.sync.trim();
        let (url, url_error) = if raw.is_empty() {
            (None, None)
        } else {
            match ServiceUrl::parse(raw, Service::Sync) {
                Ok(u) => (Some(u), None),
                Err(e) => (None, Some(format!("services.sync: {e}"))),
            }
        };
        Self {
            enabled: c.sync.enabled,
            interval: c
                .sync
                .interval
                .as_std()
                .clamp(Duration::from_secs(60), Duration::from_secs(86_400)),
            url,
            url_error,
        }
    }
}

/// What the engine needs from the daemon (fixed for its life).
pub struct Ctx {
    /// `<state>/device`.
    pub device_dir: PathBuf,
    /// The key store (`K_sync`, the device identity).
    pub key_store: Option<Arc<dyn KeyStore>>,
    /// The device identity, if given (tests; else from the key store).
    pub device_key: Option<Arc<dyn KeySigner>>,
    /// The network.
    pub exchanges: Option<Arc<dyn Exchanges>>,
    /// The sync grant.
    pub grants: Option<Arc<dyn SyncGrants>>,
    /// The clock that signs and names conflict copies.
    pub clock: Arc<dyn Clock>,
    /// Told of every conflict copy written (the `sync.conflict` event).
    pub on_conflict: Option<ConflictFn>,
}

/// What one round did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoundReport {
    /// Blobs uploaded.
    pub uploaded: u32,
    /// Remote versions applied.
    pub applied: u32,
    /// Conflict copies written.
    pub conflicts: u32,
    /// Blobs deleted on the server.
    pub deleted: u32,
    /// Blobs the server no longer lists that this device keeps.
    pub remote_gone: u32,
    /// Problems with single files (the round went on).
    pub problems: Vec<String>,
}

/// A blob fetched and opened: its name, version and file bytes.
type Fetched = (Logical, u64, Vec<u8>);

/// One device's sync.
pub struct Engine {
    /// From the configuration.
    pub settings: Settings,
    files: ConfigFiles,
    seq: Arc<Sequencer>,
    client: Option<(String, SyncClient)>,
    key: Option<SyncKey>,
    state: Option<SyncState>,
    /// Why the state or key was refused (sync stays off).
    refused: Option<String>,
    /// Blob versions whose name could not be read: not fetched again.
    ignored: HashSet<([u8; 16], u64)>,
    renewed: bool,
    loaded: bool,
}

impl Engine {
    /// An engine over `files`, signing with sequence numbers from `seq`.
    #[must_use]
    pub fn new(settings: Settings, files: ConfigFiles, seq: Arc<Sequencer>) -> Self {
        Self {
            settings,
            files,
            seq,
            client: None,
            key: None,
            state: None,
            refused: None,
            ignored: HashSet::new(),
            renewed: false,
            loaded: false,
        }
    }

    /// Replaces the file set (a configuration change).
    pub fn set_files(&mut self, files: ConfigFiles) {
        self.files = files;
    }

    /// The file set.
    #[must_use]
    pub fn files(&self) -> &ConfigFiles {
        &self.files
    }

    /// The current key's epoch.
    #[must_use]
    pub fn epoch(&self) -> Option<u32> {
        self.key.as_ref().map(|k| k.epoch)
    }

    /// Blobs tracked.
    #[must_use]
    pub fn blobs(&self) -> usize {
        self.state.as_ref().map_or(0, |s| s.blobs.len())
    }

    /// Why the state file or key was refused.
    #[must_use]
    pub fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }

    fn state_path(ctx: &Ctx) -> PathBuf {
        ctx.device_dir.join(STATE_FILE)
    }

    /// Loads `sync.json` and its key once (a refused file or a missing key
    /// keeps sync off; nothing is repaired).
    pub fn load(&mut self, ctx: &Ctx) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        match SyncState::load_opt(&Self::state_path(ctx)) {
            Ok(None) => {}
            Ok(Some(st)) => match load_key(ctx, st.epoch) {
                Ok(Some(k)) => {
                    let k = SyncKey::new(*k, st.epoch, st.ns);
                    if st.matches_key(&k) {
                        self.key = Some(k);
                        self.state = Some(st);
                    } else {
                        self.refused = Some(
                            "sync.json does not belong to the stored sync key (refused)".into(),
                        );
                    }
                }
                Ok(None) => {
                    self.refused = Some(format!(
                        "the sync key of epoch {} is not in the key store",
                        st.epoch
                    ));
                }
                Err(e) => self.refused = Some(e),
            },
            Err(e) => self.refused = Some(e.to_string()),
        }
    }

    /// The device identity that signs sync requests.
    fn signer(ctx: &Ctx) -> Result<Arc<dyn KeySigner>, String> {
        if let Some(k) = &ctx.device_key {
            return Ok(Arc::clone(k));
        }
        let store = ctx
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store for the device identity")?;
        let id = hermitty_crypto::Identity::load_or_create(
            &**store,
            crate::access_log::identity_service(),
            crate::devices::DEVICE_IDENTITY_NAME,
        )
        .map_err(|e| format!("the device identity: {e}"))?;
        Ok(Arc::new(id))
    }

    /// The client for the configured URL (built again when it changed).
    fn client(&mut self, ctx: &Ctx) -> Result<&SyncClient, String> {
        let url = match (&self.settings.url, &self.settings.url_error) {
            (Some(u), _) => u.clone(),
            (None, Some(e)) => return Err(e.clone()),
            (None, None) => return Err("no sync service is set (services.sync)".into()),
        };
        let base = url.base();
        if self.client.as_ref().is_none_or(|(b, _)| *b != base) {
            let ex = ctx
                .exchanges
                .as_ref()
                .ok_or("this daemon has no network helper for sync")?;
            let origin =
                RelayUrl::parse(&url.origin()).map_err(|e| format!("services.sync: {e}"))?;
            let exchange = ex.pinned_sync(&origin, REQUEST_TIMEOUT);
            let grant = ctx.grants.as_ref().and_then(|g| g.current());
            let c = SyncClient::new(
                exchange,
                url,
                Self::signer(ctx)?,
                grant,
                Arc::clone(&self.seq),
            )
            .with_clock(Arc::clone(&ctx.clock));
            if let Some(st) = &self.state {
                for b in &st.blobs {
                    c.note_seen(&st.ns, &b.id, b.version);
                }
            }
            self.client = Some((base, c));
        }
        self.client
            .as_ref()
            .map(|(_, c)| c)
            .ok_or_else(|| "no sync client".into())
    }

    /// Calls the server; after a `401 unauthorized` asks for a new grant
    /// once per round and tries again (9.8, 10.1: a deny-listed subject
    /// gets `401` here, and the grant endpoint then says `not_entitled`).
    fn call<T>(
        &mut self,
        ctx: &Ctx,
        mut f: impl FnMut(&SyncClient) -> Result<T, SyncError>,
    ) -> Result<T, SyncError> {
        let r = f(self.client(ctx).map_err(SyncError::Service)?);
        match r {
            Err(SyncError::Server {
                code: ServerCode::Unauthorized,
                ..
            }) if !self.renewed => {
                self.renewed = true;
                let Some(g) = &ctx.grants else {
                    return r;
                };
                match g.renew() {
                    Renewal::Renewed(grant) => {
                        if let Some((_, c)) = &self.client {
                            c.set_grant(Some(grant));
                        }
                        f(self.client(ctx).map_err(SyncError::Service)?)
                    }
                    Renewal::NotEntitled(reason) => Err(SyncError::Service(if reason.is_empty() {
                        "this device is not entitled to the sync service".into()
                    } else {
                        format!(
                            "this device is not entitled to the sync service: {}",
                            clean(&reason)
                        )
                    })),
                    Renewal::Unavailable(why) => Err(SyncError::Service(format!(
                        "the sync grant could not be renewed: {}",
                        clean(&why)
                    ))),
                }
            }
            other => other,
        }
    }

    /// Makes sure a key and state exist: the first device that enables
    /// sync creates `K_sync` and the namespace (11.1).
    fn ensure_key(&mut self, ctx: &Ctx) -> Result<(), String> {
        if let Some(r) = &self.refused {
            return Err(r.clone());
        }
        if self.key.is_some() {
            return Ok(());
        }
        let k = SyncKey::generate(1).map_err(|e| e.to_string())?;
        self.adopt(ctx, k)
    }

    /// Takes `k` as this device's key (enable, join, recovery): the key
    /// goes to the key store, a fresh `sync.json` is written. The previous
    /// key's entry is removed.
    pub fn adopt(&mut self, ctx: &Ctx, k: SyncKey) -> Result<(), String> {
        let store = ctx
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store for the sync key")?;
        store
            .put(&key_service(), &key_name(k.epoch), k.key())
            .map_err(|e| format!("the key store refused the sync key: {e}"))?;
        let st = SyncState::for_key(&k);
        save_state(ctx, &st)?;
        if let Some(old) = self.key.take()
            && old.epoch != k.epoch
        {
            let _ = store.delete(&key_service(), &key_name(old.epoch));
        }
        self.key = Some(k);
        self.state = Some(st);
        self.refused = None;
        self.ignored.clear();
        // Versions seen belong to the namespace: a new client starts clean.
        self.client = None;
        Ok(())
    }

    /// The parts of the current key, for the join wrap and the recovery
    /// code: `(ns, epoch, K_sync)`.
    pub fn key_parts(&self) -> Result<KeyParts, String> {
        let k = self
            .key
            .as_ref()
            .ok_or("this device holds no sync key (enable sync or join first)")?;
        Ok((k.ns, k.epoch, Zeroizing::new(*k.key())))
    }

    /// Before each operation: loaded, enabled, a client and a key; one
    /// grant renewal allowed again.
    fn ready(&mut self, ctx: &Ctx) -> Result<(), String> {
        self.load(ctx);
        self.renewed = false;
        if !self.settings.enabled {
            return Err("sync is not enabled on this device (sync.enabled)".into());
        }
        self.client(ctx)?;
        self.ensure_key(ctx)
    }

    /// One round over every synced file (11.5).
    pub fn round(&mut self, ctx: &Ctx) -> Result<RoundReport, String> {
        self.ready(ctx)?;
        let mut report = RoundReport::default();
        let r = self.round_inner(ctx, &mut report);
        if let Some(st) = &self.state {
            save_state(ctx, st)?;
        }
        r.map(|()| report)
    }

    fn round_inner(&mut self, ctx: &Ctx, report: &mut RoundReport) -> Result<(), String> {
        let (ns, ids_known) = {
            let k = self.key.as_ref().ok_or("no sync key")?;
            let mut known: HashSet<[u8; 16]> = self
                .state
                .as_ref()
                .map(|s| s.blobs.iter().map(|b| b.id).collect())
                .unwrap_or_default();
            for f in self.files.files() {
                known.insert(blob_id(k, &f.logical));
            }
            (k.ns, known)
        };
        let list = self.call(ctx, |c| c.list(&ns)).map_err(|e| describe(&e))?;
        let remote: BTreeMap<[u8; 16], u64> = list.iter().map(|b| (b.id, b.version)).collect();
        // Blobs another device created: their names are inside them.
        let mut fetched: HashMap<[u8; 16], Fetched> = HashMap::new();
        for b in &list {
            if ids_known.contains(&b.id) || self.ignored.contains(&(b.id, b.version)) {
                continue;
            }
            match self.fetch(ctx, &b.id) {
                Ok(x) => {
                    fetched.insert(b.id, x);
                }
                Err(e) => {
                    self.ignored.insert((b.id, b.version));
                    report.problems.push(e);
                }
            }
        }
        let mut names: BTreeSet<String> =
            self.files.files().into_iter().map(|f| f.logical).collect();
        if let Some(st) = &self.state {
            names.extend(st.blobs.iter().map(|b| b.logical.clone()));
        }
        names.extend(fetched.values().map(|(l, _, _)| l.to_string()));
        for name in names {
            let Ok(l) = Logical::parse(&name) else {
                continue;
            };
            if self.files.path_for(&l).is_none()
                || (matches!(l, Logical::Theme(_)) && !is_theme_file(&l))
            {
                continue;
            }
            let id = {
                let k = self.key.as_ref().ok_or("no sync key")?;
                blob_id(k, &name)
            };
            let pre = fetched.remove(&id);
            if let Err(e) = self.sync_one(ctx, &l, id, remote.get(&id).copied(), pre, report) {
                if e.fatal {
                    return Err(e.message);
                }
                report.problems.push(e.message);
            }
        }
        Ok(())
    }

    fn fetch(&mut self, ctx: &Ctx, id: &[u8; 16]) -> Result<Fetched, String> {
        let ns = self.key.as_ref().ok_or("no sync key")?.ns;
        let (blob, v) = self
            .call(ctx, |c| c.get(&ns, id))
            .map_err(|e| describe(&e))?;
        let k = self.key.as_ref().ok_or("no sync key")?;
        let plain = open_blob(k, id, v, &blob)
            .map_err(|_| "a blob that does not open with this key (ignored)".to_owned())?;
        let (l, content) = unframe(k, id, &plain)?;
        Ok((l, v, content))
    }

    fn record(&mut self, name: &str) -> Result<&mut hermitty_sync::BlobRecord, String> {
        let k = self.key.as_ref().ok_or("no sync key")?;
        self.state
            .as_mut()
            .ok_or("no sync state")?
            .record_mut(k, name)
            .map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_lines)]
    fn sync_one(
        &mut self,
        ctx: &Ctx,
        l: &Logical,
        id: [u8; 16],
        mut remote: Option<u64>,
        mut pre: Option<Fetched>,
        report: &mut RoundReport,
    ) -> Result<(), OneError> {
        let name = l.to_string();
        let ns = self
            .key
            .as_ref()
            .ok_or_else(|| OneError::fatal("no sync key"))?
            .ns;
        for _ in 0..ATTEMPTS {
            let rec = self.state.as_ref().and_then(|s| s.record(&name)).cloned();
            let local_bytes = self.files.read_synced(l).map_err(OneError::file)?;
            let local = local_bytes.as_deref().map(sha256);
            match plan(rec.as_ref(), local, remote) {
                Plan::InSync => return Ok(()),
                Plan::RemoteGone => {
                    // Never delete a local file on the server's word alone.
                    report.remote_gone += 1;
                    return Ok(());
                }
                Plan::Rollback { seen, offered } => {
                    return Err(OneError::file(format!(
                        "{name}: the sync server offered version {offered} after version {seen} (refused)"
                    )));
                }
                Plan::Upload { cas } => {
                    let Some(bytes) = local_bytes else {
                        return Ok(());
                    };
                    let k = self
                        .key
                        .as_ref()
                        .ok_or_else(|| OneError::fatal("no sync key"))?;
                    let sealed = frame(&name, &bytes)
                        .and_then(|p| seal_blob(k, &id, cas + 1, &p).map_err(|e| e.to_string()))
                        .map_err(OneError::file)?;
                    match self.call(ctx, |c| c.put(&ns, &id, cas, &sealed)) {
                        Ok(()) => {
                            let r = self.record(&name).map_err(OneError::file)?;
                            r.version = cas + 1;
                            r.applied = local;
                            r.uploaded = local;
                            report.uploaded += 1;
                            return Ok(());
                        }
                        Err(SyncError::Conflict(c)) => {
                            // Someone else wrote first: look at what is there.
                            match self.fetch_or_gone(ctx, &id)? {
                                Some(f) => {
                                    remote = Some(f.1);
                                    pre = Some(f);
                                }
                                None => {
                                    // A tombstone: re-create above it.
                                    let r = self.record(&name).map_err(OneError::file)?;
                                    r.version = r.version.max(c);
                                    remote = None;
                                }
                            }
                        }
                        Err(e) => return Err(OneError::server(&name, &e)),
                    }
                }
                Plan::Fetch => {
                    let want = remote.unwrap_or(0);
                    let got = match pre.take().filter(|f| f.1 == want) {
                        Some(f) => Some(f),
                        None => self.fetch_or_gone(ctx, &id)?,
                    };
                    let Some((fl, v, content)) = got else {
                        // Deleted since the list: look again.
                        remote = None;
                        continue;
                    };
                    if &fl != l {
                        return Err(OneError::file(format!(
                            "{name}: the blob names another file (ignored)"
                        )));
                    }
                    if v < want {
                        return Err(OneError::file(format!(
                            "{name}: the sync server offered version {v} after version {want} (refused)"
                        )));
                    }
                    let remote_h = sha256(&content);
                    let now = ctx.clock.wall_ms();
                    let written = match resolve_fetched(rec.as_ref(), local, remote_h) {
                        Resolution::Equal => Applied::Unchanged,
                        Resolution::Apply => self
                            .files
                            .write(l, &content, false, now)
                            .map_err(OneError::file)?,
                        Resolution::ApplyKeepingLocalCopy => self
                            .files
                            .write(l, &content, true, now)
                            .map_err(OneError::file)?,
                    };
                    match &written {
                        Applied::Unchanged => {}
                        Applied::Written => report.applied += 1,
                        Applied::Conflict(copy) => {
                            report.applied += 1;
                            report.conflicts += 1;
                            if let Some(f) = &ctx.on_conflict {
                                f(&name, copy);
                            }
                        }
                    }
                    if let Some(st) = self.state.as_mut() {
                        st.observe(&id, v)
                            .map_err(|e| OneError::file(e.to_string()))?;
                    }
                    let r = self.record(&name).map_err(OneError::file)?;
                    r.version = r.version.max(v);
                    r.applied = Some(remote_h);
                    return Ok(());
                }
                Plan::DeleteRemote { cas } => match self.call(ctx, |c| c.delete(&ns, &id, cas)) {
                    Ok(()) => {
                        let r = self.record(&name).map_err(OneError::file)?;
                        r.version = cas + 1;
                        r.applied = None;
                        r.uploaded = None;
                        report.deleted += 1;
                        return Ok(());
                    }
                    Err(SyncError::Conflict(_)) => match self.fetch_or_gone(ctx, &id)? {
                        Some(f) => {
                            remote = Some(f.1);
                            pre = Some(f);
                        }
                        None => remote = None,
                    },
                    Err(e) if e.is_not_found() => {
                        let r = self.record(&name).map_err(OneError::file)?;
                        r.applied = None;
                        return Ok(());
                    }
                    Err(e) => return Err(OneError::server(&name, &e)),
                },
            }
        }
        Err(OneError::file(format!(
            "{name}: still changing on the server; tried again at the next round"
        )))
    }

    /// Fetches a blob; `None` when the server says it is absent or deleted.
    fn fetch_or_gone(&mut self, ctx: &Ctx, id: &[u8; 16]) -> Result<Option<Fetched>, OneError> {
        let ns = self
            .key
            .as_ref()
            .ok_or_else(|| OneError::fatal("no sync key"))?
            .ns;
        match self.call(ctx, |c| c.get(&ns, id)) {
            Ok((blob, v)) => {
                let k = self
                    .key
                    .as_ref()
                    .ok_or_else(|| OneError::fatal("no sync key"))?;
                let plain = open_blob(k, id, v, &blob).map_err(|_| {
                    OneError::file("a blob that does not open with this key (ignored)")
                })?;
                let (l, content) = unframe(k, id, &plain).map_err(OneError::file)?;
                Ok(Some((l, v, content)))
            }
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(OneError::server("a blob", &e)),
        }
    }

    /// `sync rotate` (11.3): a final round, then a new `K_sync`, epoch and
    /// namespace; every live blob is copied under the new key, the old
    /// namespace is deleted and the old key removed. Every other device
    /// must join again (with an invitation or the new recovery code).
    ///
    /// A new namespace as well as a new key (our choice): under the `none`
    /// authorizer the namespace id is the only capability for writes and
    /// deletes (owner question 29), and the device being locked out knows
    /// the old one.
    pub fn rotate(&mut self, ctx: &Ctx) -> Result<(), String> {
        self.round(ctx)?;
        let old = self.key.as_ref().ok_or("no sync key")?;
        let old_ns = old.ns;
        let old_epoch = old.epoch;
        let next_epoch = old_epoch
            .checked_add(1)
            .ok_or("the sync key epoch is exhausted")?;
        // Everything live under the old key, opened.
        let list = self
            .call(ctx, |c| c.list(&old_ns))
            .map_err(|e| describe(&e))?;
        let mut contents: Vec<(String, Vec<u8>)> = Vec::new();
        for b in &list {
            match self.fetch(ctx, &b.id) {
                Ok((l, _, content)) => contents.push((l.to_string(), content)),
                Err(e) => return Err(format!("rotation stopped, nothing changed: {e}")),
            }
        }
        let new = SyncKey::generate(next_epoch).map_err(|e| e.to_string())?;
        let store = ctx
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store for the sync key")?;
        store
            .put(&key_service(), &key_name(new.epoch), new.key())
            .map_err(|e| format!("the key store refused the sync key: {e}"))?;
        let mut st = SyncState::for_key(&new);
        let client = self.client(ctx)?;
        for (name, content) in &contents {
            let id = blob_id(&new, name);
            let sealed = frame(name, content)
                .and_then(|p| seal_blob(&new, &id, 1, &p).map_err(|e| e.to_string()))?;
            client
                .put(&new.ns, &id, 0, &sealed)
                .map_err(|e| format!("rotation: {}", describe(&e)))?;
            let h = Some(sha256(content));
            let r = st.record_mut(&new, name).map_err(|e| e.to_string())?;
            r.version = 1;
            r.applied = h;
            r.uploaded = h;
        }
        save_state(ctx, &st)?;
        // The new key is in force; the rest is clean-up.
        let _ = client.delete_namespace(&old_ns);
        let _ = store.delete(&key_service(), &key_name(old_epoch));
        self.key = Some(new);
        self.state = Some(st);
        self.ignored.clear();
        Ok(())
    }

    /// A join wrap of the current key under a fresh secret `j`, bound to
    /// `aad_id` (an invitation id at pairing, a mailbox id for re-join;
    /// 11.3): `(j, wrap)`. `j` goes only into the QR or URI.
    pub fn join_material(
        &mut self,
        ctx: &Ctx,
        aad_id: &[u8; 16],
    ) -> Result<(Zeroizing<[u8; 32]>, Vec<u8>), String> {
        self.load(ctx);
        let (ns, epoch, k) = self.key_parts()?;
        let j = Zeroizing::new(
            hermitty_crypto::random::<32>().map_err(|_| "no random source".to_owned())?,
        );
        let wrap = hermitty_pairing::join_wrap(&j, aad_id, &ns, epoch, &k);
        if wrap.is_empty() {
            return Err("no random source".into());
        }
        Ok((j, wrap))
    }

    /// `sync invite` (11.3): a join wrap in the sync server's mailbox
    /// under the user's namespace, and the re-join URI that opens it
    /// (valid 10 minutes).
    pub fn invite(&mut self, ctx: &Ctx) -> Result<hermitty_pairing::JoinUri, String> {
        self.ready(ctx)?;
        let mailbox_id: [u8; 16] =
            hermitty_crypto::random().map_err(|_| "no random source".to_owned())?;
        let (j, wrap) = self.join_material(ctx, &mailbox_id)?;
        let ns = self.key_parts()?.0;
        self.call(ctx, |c| c.mailbox_put_in(&ns, &mailbox_id, &wrap))
            .map_err(|e| describe(&e))?;
        let base = self
            .settings
            .url
            .as_ref()
            .map(ServiceUrl::base)
            .ok_or("no sync service is set")?;
        Ok(hermitty_pairing::JoinUri {
            sync_url: base,
            mailbox_id,
            join: hermitty_pairing::Secret::new(&j[..]),
            expires_ms: ctx.clock.wall_ms() + 600_000,
        })
    }

    /// `sync join` (11.3): takes the wrap from the mailbox (once; the
    /// server deletes it), unwraps it with the URI's secret and adopts the
    /// key. The URI's sync service must be the configured one.
    pub fn join(&mut self, ctx: &Ctx, uri: &hermitty_pairing::JoinUri) -> Result<(), String> {
        self.load(ctx);
        self.renewed = false;
        if !self.settings.enabled {
            return Err("sync is not enabled on this device (sync.enabled)".into());
        }
        let configured = self
            .settings
            .url
            .as_ref()
            .map(ServiceUrl::base)
            .ok_or("set the sync service (services.sync) before joining")?;
        let offered = ServiceUrl::parse(&uri.sync_url, Service::Sync)
            .map_err(|e| format!("the join URI's sync service: {e}"))?
            .base();
        if offered != configured {
            return Err(
                "the join URI names another sync service than this device's services.sync".into(),
            );
        }
        if uri.expires_ms <= ctx.clock.wall_ms() {
            return Err("the join URI has expired".into());
        }
        let id = uri.mailbox_id;
        let wrap = self
            .call(ctx, |c| c.mailbox_take(&id))
            .map_err(|e| describe(&e))?
            .ok_or("no join wrap is waiting (expired, or already taken)")?;
        let j: [u8; 32] = uri
            .join
            .as_bytes()
            .try_into()
            .map_err(|_| "the join URI's secret".to_owned())?;
        let j = Zeroizing::new(j);
        self.adopt_wrap(ctx, &j, &id, &wrap)
    }

    /// Adopts the key in a join wrap (the mailbox's, or `JoinWrap` after a
    /// pairing with `join`, 11.3).
    pub fn adopt_wrap(
        &mut self,
        ctx: &Ctx,
        j: &[u8; 32],
        aad_id: &[u8; 16],
        wrap: &[u8],
    ) -> Result<(), String> {
        self.load(ctx);
        let (ns, epoch, k) = hermitty_pairing::join_unwrap(j, aad_id, wrap)
            .ok_or("the join wrap does not open with this secret")?;
        self.adopt(ctx, SyncKey::new(*k, epoch, ns))
    }

    /// Adopts the key in a recovery code (11.3).
    pub fn recover(&mut self, ctx: &Ctx, code: &str) -> Result<(), String> {
        self.load(ctx);
        let (ns, epoch, k) = hermitty_pairing::recovery_code_decode(code)
            .map_err(|_| "not a valid recovery code".to_owned())?;
        self.adopt(ctx, SyncKey::new(*k, epoch, ns))
    }
}

/// A problem with one blob: `fatal` stops the round.
struct OneError {
    fatal: bool,
    message: String,
}

impl OneError {
    fn fatal(m: impl Into<String>) -> Self {
        Self {
            fatal: true,
            message: m.into(),
        }
    }

    fn file(m: impl Into<String>) -> Self {
        Self {
            fatal: false,
            message: m.into(),
        }
    }

    /// A server refusal: the whole round stops for answers that will not
    /// change by the next file (credentials, account, limits, clock, a
    /// malformed request).
    fn server(name: &str, e: &SyncError) -> Self {
        let fatal = matches!(
            e.code(),
            Some(
                ServerCode::Unauthorized
                    | ServerCode::Stale
                    | ServerCode::Forbidden
                    | ServerCode::Limited
                    | ServerCode::BadRequest
                    | ServerCode::Internal
                    | ServerCode::Unknown
            )
        ) || matches!(e, SyncError::Service(_));
        Self {
            fatal,
            message: format!("{name}: {}", describe(e)),
        }
    }
}

/// The user's text for a sync error (our own words; nothing the server
/// sent is repeated).
#[must_use]
pub fn describe(e: &SyncError) -> String {
    match e {
        SyncError::Server { status, code } => match code {
            ServerCode::BadRequest => format!(
                "the sync server refused a request as malformed ({status} bad_request): a fault in this client, not retried"
            ),
            ServerCode::Unauthorized => format!(
                "the sync server refused this device's signature or grant ({status} unauthorized)"
            ),
            ServerCode::Forbidden => {
                format!("the sync namespace belongs to another account ({status} forbidden)")
            }
            ServerCode::Limited => format!(
                "the sync service's limits were reached ({status} limited); tried again later"
            ),
            ServerCode::TooLarge => format!("a file is too large for the sync service ({status})"),
            ServerCode::Replay => {
                format!("the sync server refused a repeated request number ({status} replay)")
            }
            _ => e.to_string(),
        },
        _ => e.to_string(),
    }
}

/// Keeps a service's free text short and printable.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(256).collect()
}

fn load_key(ctx: &Ctx, epoch: u32) -> Result<Option<Zeroizing<[u8; 32]>>, String> {
    let store = ctx
        .key_store
        .as_ref()
        .ok_or("this daemon has no key store for the sync key")?;
    match store.get(&key_service(), &key_name(epoch)) {
        Ok(None) => Ok(None),
        Ok(Some(v)) => {
            let v = Zeroizing::new(v);
            let k: [u8; 32] = v[..]
                .try_into()
                .map_err(|_| "the stored sync key is damaged (refused)".to_owned())?;
            Ok(Some(Zeroizing::new(k)))
        }
        Err(e) => Err(format!("the key store: {e}")),
    }
}

fn save_state(ctx: &Ctx, st: &SyncState) -> Result<(), String> {
    crate::persist::ensure_private_dir(&ctx.device_dir).map_err(|e| e.to_string())?;
    st.save(&ctx.device_dir.join(STATE_FILE))
        .map_err(|e| e.to_string())
}
