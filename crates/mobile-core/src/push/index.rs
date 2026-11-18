//! `push.json` from the core's side (mobile spec 6.3): one writer in the
//! process (the module's file lock), the hosts index kept in step with
//! `daemons.json`, and the device key's relay seq stored in it.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use hermitty_crypto::KeyId;
use hermitty_mobile_push::open::state::{HostEntry, MAX_HOSTS, MAX_NAME, PushFile, StateError};
use hermitty_pairing::KnownDaemons;
use hermitty_relay_client::SeqStore;

use crate::api::CoreError;
use crate::api::ctx::Ctx;

/// `<state>` as a path.
pub fn state_dir(ctx: &Ctx) -> PathBuf {
    PathBuf::from(&ctx.config.state_dir)
}

fn storage(e: &StateError) -> CoreError {
    CoreError::Storage {
        message: e.to_string(),
    }
}

/// Loads `push.json`.
pub fn load(ctx: &Ctx) -> Result<PushFile, CoreError> {
    let _g = ctx.push.file_lock();
    PushFile::load(&state_dir(ctx)).map_err(|e| storage(&e))
}

/// Runs `f` on `push.json` under the file lock and saves it when `f`
/// changed it.
pub fn update<R>(ctx: &Ctx, f: impl FnOnce(&mut PushFile) -> R) -> Result<R, CoreError> {
    let _g = ctx.push.file_lock();
    let dir = state_dir(ctx);
    let mut file = PushFile::load(&dir).map_err(|e| storage(&e))?;
    let before = file.clone();
    let r = f(&mut file);
    if file != before {
        file.save(&dir).map_err(|e| storage(&e))?;
    }
    Ok(r)
}

/// A known daemon's name as the index keeps it (no control characters,
/// at most 255 bytes).
fn clean_name(s: &str) -> String {
    let mut out = hermitty_relay_client::notice::sanitise(s);
    while out.len() > MAX_NAME {
        out.pop();
    }
    out
}

/// Brings the hosts index in step with `daemons.json`: new hosts are
/// added with notifications on, names and epochs follow the file,
/// forgotten hosts leave the index and every relay's told list. At most
/// [`MAX_HOSTS`] hosts are indexed (the opener's bound).
pub fn sync_hosts(ctx: &Ctx) -> Result<(), CoreError> {
    let path = state_dir(ctx).join("device").join("daemons.json");
    let known = KnownDaemons::load(&path).map_err(|e| CoreError::Storage {
        message: format!("known hosts: {e}"),
    })?;
    update(ctx, |f| apply_known(f, &known))
}

/// The pure part of [`sync_hosts`].
pub fn apply_known(f: &mut PushFile, known: &KnownDaemons) {
    let ids: Vec<String> = known
        .daemons
        .iter()
        .take(MAX_HOSTS)
        .map(|d| d.key.key_id().hex())
        .collect();
    f.hosts.retain(|h| ids.contains(&h.id));
    for r in &mut f.relays {
        r.told.retain(|h| ids.contains(h));
    }
    for (d, id) in known.daemons.iter().zip(&ids) {
        let name = clean_name(&d.name);
        match f.host_mut(id) {
            Some(h) => {
                h.name = name;
                h.epoch = d.notify_epoch;
            }
            None => f.hosts.push(HostEntry {
                id: id.clone(),
                name,
                epoch: d.notify_epoch,
                push: true,
                relay: None,
                watch: None,
                failure: None,
            }),
        }
    }
}

/// The device key's last relay seq, kept in `push.json` so it grows
/// across restarts (the relay refuses a seq that does not).
pub struct FileSeq {
    pub(crate) dir: PathBuf,
    pub(crate) lock: Arc<Mutex<()>>,
}

impl SeqStore for FileSeq {
    fn load(&self, _key: &KeyId) -> Result<u64, String> {
        let _g = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        PushFile::load(&self.dir)
            .map(|f| f.seq)
            .map_err(|e| e.to_string())
    }

    fn store(&self, _key: &KeyId, seq: u64) -> Result<(), String> {
        let _g = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut f = PushFile::load(&self.dir).map_err(|e| e.to_string())?;
        f.seq = seq;
        f.save(&self.dir).map_err(|e| e.to_string())
    }
}
