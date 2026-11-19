//! `push.json` from the core's side (mobile spec 6.3): one writer in the
//! process (the module's file lock), the hosts index kept in step with
//! `daemons.json`, and the device key's relay seq stored in it.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use crabitty_crypto::KeyId;
use crabitty_mobile_push::open::state::{HostEntry, MAX_HOSTS, MAX_NAME, PushFile, StateError};
use crabitty_pairing::KnownDaemons;
use crabitty_relay_client::SeqStore;

use crate::api::CoreError;
use crate::api::ctx::Ctx;

/// `<state>` as a path.
pub fn state_dir(ctx: &Ctx) -> PathBuf {
    PathBuf::from(&ctx.config.state_dir)
}

fn storage(e: &StateError) -> CoreError {
    CoreError::Storage {
        detail: e.to_string(),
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
    let mut out = crabitty_relay_client::notice::sanitise(s);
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
        detail: format!("known hosts: {e}"),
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

/// Moves host `old`'s entry to `new` after a promoted rotation (7.3): its
/// push setting, relay, watch and failure are kept, and every relay's told
/// list names the new id. An entry already under `new` stays and `old`'s
/// goes.
pub fn rekey(f: &mut PushFile, old: &str, new: &str) {
    if f.host(new).is_some() {
        f.hosts.retain(|h| h.id != old);
    } else if let Some(h) = f.host_mut(old) {
        h.id = new.to_owned();
    }
    for r in &mut f.relays {
        for h in &mut r.told {
            if h == old {
                new.clone_into(h);
            }
        }
        let mut seen = std::collections::HashSet::new();
        r.told.retain(|h| seen.insert(h.clone()));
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

#[cfg(test)]
mod tests {
    use crabitty_mobile_push::open::state::RelayEntry;

    use super::*;

    fn host(id: &str) -> HostEntry {
        HostEntry {
            id: id.into(),
            name: "h".into(),
            epoch: 3,
            push: false,
            relay: Some("https://relay.example.org".into()),
            watch: Some("ab".repeat(16)),
            failure: None,
        }
    }

    #[test]
    fn a_rekey_keeps_the_host_settings_and_moves_the_told_lists() {
        let (old, new, other) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
        let mut f = PushFile {
            hosts: vec![host(&old), host(&other)],
            relays: vec![RelayEntry {
                url: "https://relay.example.org".into(),
                push_id: "0".repeat(32),
                provider: "fcm".into(),
                token_sha256: "0".repeat(64),
                told: vec![old.clone(), other.clone()],
                vapid: None,
                inbox_after: 0,
            }],
            ..PushFile::default()
        };
        rekey(&mut f, &old, &new);
        let h = f.host(&new).expect("moved");
        assert!(!h.push && h.watch.is_some() && h.epoch == 3, "fields kept");
        assert!(f.host(&old).is_none());
        assert_eq!(f.relays[0].told, vec![new.clone(), other.clone()]);
        // Already known under the new id: the old entry goes, no duplicate.
        f.hosts.push(host(&old));
        f.relays[0].told.push(old.clone());
        rekey(&mut f, &old, &new);
        assert_eq!(f.hosts.len(), 2);
        assert_eq!(f.relays[0].told, vec![new, other]);
    }
}
