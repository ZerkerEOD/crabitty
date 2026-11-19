//! The bodies of the exported functions (MPUSH; mobile spec 8.3, 8.4,
//! 11.3) and the formats this crate owns: `push.json` ([`state`]),
//! `push-seen.json` and its lock ([`seen`]), RFC 8291 ([`webpush`]).
//!
//! Opening a push (8.3): the provider's field `h` is base64url of the
//! relay's payload `P` ([`decode_field`]); `P` is either a daemon's sealed
//! event (`0x01 ‖ nonce ‖ ciphertext`, `K_push`, AAD with the `push_id`)
//! or a relay's dead-man's-switch notice `{"v":1,"notice":…,"handle":…}`
//! (Phase 6 spec 10.3, 10.4). A sealed event is tried with each `push_id`
//! of `push.json` against each indexed host's current and previous
//! `K_notify` epoch, at most [`MAX_ATTEMPTS`] tries in all; a notice
//! under the `K_notify` of the host whose watch handle it names. Events
//! older than a day (or dated more than ten minutes ahead) are `Stale`;
//! an event id seen in the last day is `Duplicate`. Nothing here logs,
//! and no secret leaves this module.

use std::path::Path;
use std::sync::Arc;

use crabitty_crypto::zeroize::Zeroizing;
use crabitty_relay_client::encoding::{b64_decode, hex_decode, hex_encode};
use crabitty_relay_client::push::{
    MAX_AGE_MS, MAX_FUTURE_MS, MAX_TRIAL_KEYS, PushDelivery, PushPayload, k_push, open_push_indexed,
};
use crabitty_relay_client::{NotifyKey, open_notice};

use crate::{NotificationContent, PushKeyStore, PushOpen};

mod files;
#[doc(hidden)]
pub mod fuzz;
pub mod seen;
pub mod state;
pub mod webpush;

pub use files::{MOBILE_DIR, create_dir, path as state_path, read as read_file, write_atomic};

/// The most decryption attempts per payload (Phase 6 spec 10.3).
pub const MAX_ATTEMPTS: usize = MAX_TRIAL_KEYS;
/// The longest provider field `h` accepted (base64url of the largest
/// payload, a notice of at most 4 KiB).
pub const MAX_FIELD: usize = 6 << 10;

/// The key-store service of `K_notify` and tickets (`<APP_ID>.relay`, 6.2).
#[must_use]
pub fn relay_service() -> String {
    format!("{}.relay", crabitty_brand::APP_ID)
}

/// The key-store service of the Web Push keys (`<APP_ID>.push`, 6.2, 8.4).
#[must_use]
pub fn push_service() -> String {
    format!("{}.push", crabitty_brand::APP_ID)
}

/// The key-store name of a daemon's `K_notify` of `epoch`
/// (`pair-<daemon key id>-<epoch>`, as the desktop names it).
#[must_use]
pub fn k_notify_name(host: &str, epoch: u32) -> String {
    format!("pair-{host}-{epoch}")
}

/// The key-store name of the Web Push private scalar (64 hex).
pub const WEBPUSH_PRIVATE: &str = "webpush-private";
/// The key-store name of the Web Push auth secret (32 hex).
pub const WEBPUSH_AUTH: &str = "webpush-auth";

/// A stored secret: the key store keeps bytes as lowercase hex (the
/// crypto crate's `KeychainStore`); anything else is no key.
fn stored<const N: usize>(
    store: &dyn PushKeyStore,
    service: &str,
    name: &str,
) -> Option<Zeroizing<[u8; N]>> {
    let v = Zeroizing::new(store.get(service.to_owned(), name.to_owned())?);
    hex_decode::<N>(&v).map(Zeroizing::new)
}

/// A host's `K_notify` of `epoch` from the key store.
#[must_use]
pub fn k_notify(store: &dyn PushKeyStore, host: &str, epoch: u32) -> Option<Zeroizing<[u8; 32]>> {
    stored::<32>(store, &relay_service(), &k_notify_name(host, epoch))
}

/// The headline of an event kind: a short sentence the shells show as
/// the notification's title line (5.7). Unknown kinds get a neutral one.
#[must_use]
pub fn headline(kind: &str) -> &'static str {
    match kind {
        "command.finished" => "Command finished",
        "command.failed" => "Command failed",
        "session.exited" => "Session ended",
        "session.created" => "Session started",
        "bell" => "Bell",
        "host.unreachable" => "Host unreachable",
        "host.recovered" => "Host reachable again",
        "transport.lost" => "Connection lost",
        "device.revoked" => "Device removed",
        "plugin:agents/permission" => "An agent asks for permission",
        "plugin:agents/waiting" => "An agent is waiting",
        "plugin:agents/finished" => "An agent finished",
        _ => "Activity on a host",
    }
}

/// The candidate keys of the hosts index: per host the current and the
/// previous epoch's `K_notify` (those the key store holds), in index
/// order, at most [`MAX_ATTEMPTS`].
fn notify_keys(
    file: &state::PushFile,
    store: &dyn PushKeyStore,
    only: Option<&str>,
) -> Vec<(usize, Zeroizing<[u8; 32]>)> {
    let mut out = Vec::new();
    for (i, h) in file.hosts.iter().enumerate() {
        if only.is_some_and(|w| h.watch.as_deref() != Some(w)) {
            continue;
        }
        let epochs = [Some(h.epoch), h.epoch.checked_sub(1)];
        for e in epochs.into_iter().flatten() {
            if out.len() >= MAX_ATTEMPTS {
                return out;
            }
            if let Some(k) = k_notify(store, &h.id, e) {
                out.push((i, k));
            }
        }
    }
    out
}

fn content_of_payload(host: &state::HostEntry, p: &PushPayload) -> NotificationContent {
    NotificationContent {
        host: host.id.clone(),
        host_name: crabitty_relay_client::notice::sanitise(&host.name),
        kind: p.kind.clone(),
        headline: headline(&p.kind).to_owned(),
        session: (!p.session.is_empty()).then(|| p.session.clone()),
        title: p.title.clone(),
        at_ms: p.at_ms,
        event_id: p.id.clone(),
        collapse: None,
    }
}

/// Records `id` in push-seen.json: `Duplicate` when seen in the last
/// day, else the notification (also when suppression is unavailable).
pub fn record(
    dir: &Path,
    id: &str,
    at_ms: u64,
    now_ms: u64,
    content: NotificationContent,
) -> PushOpen {
    match seen::check_and_record(dir, id, at_ms, now_ms) {
        seen::Seen::Duplicate => PushOpen::Duplicate,
        seen::Seen::New | seen::Seen::Unavailable => PushOpen::Notification { content },
    }
}

fn open_sealed(
    dir: &Path,
    file: &state::PushFile,
    store: &dyn PushKeyStore,
    sealed: &[u8],
    now_ms: u64,
) -> PushOpen {
    let keys = notify_keys(file, store, None);
    let k_push: Zeroizing<Vec<[u8; 32]>> =
        Zeroizing::new(keys.iter().map(|(_, k)| k_push(k)).collect());
    let mut budget = MAX_ATTEMPTS;
    for push_id in file.push_ids() {
        let n = k_push.len().min(budget);
        if n == 0 {
            break;
        }
        budget -= n;
        let Some((i, p)) = open_push_indexed(&k_push[..n], &push_id, sealed) else {
            continue;
        };
        if p.at_ms.saturating_add(MAX_AGE_MS) < now_ms
            || p.at_ms > now_ms.saturating_add(MAX_FUTURE_MS)
        {
            return PushOpen::Stale;
        }
        let host = &file.hosts[keys[i].0];
        let content = content_of_payload(host, &p);
        return record(dir, &p.id, p.at_ms, now_ms, content);
    }
    PushOpen::Unreadable
}

/// Records the notice `id` delivered for a firing at `event_ms` (the
/// inbox entry's `fired_at`, or a push's arrival): `Duplicate` only for a
/// repeat of the same firing ([`seen::NOTICE_REPEAT_MS`]), so a second
/// outage of a host the same day shows again.
pub fn record_notice(
    dir: &Path,
    id: &str,
    event_ms: u64,
    now_ms: u64,
    content: NotificationContent,
) -> PushOpen {
    match seen::check_and_record_notice(dir, id, event_ms, now_ms) {
        seen::Seen::Duplicate => PushOpen::Duplicate,
        seen::Seen::New | seen::Seen::Unavailable => PushOpen::Notification { content },
    }
}

/// The id a notice is remembered by: notices are sealed once per watch
/// and delivered at every outage, so the sealed bytes name the notice (and
/// the firing's time tells outages apart, [`record_notice`]).
fn notice_id(sealed: &[u8]) -> String {
    let h = crabitty_crypto::sha256(sealed);
    format!("n-{}", hex_encode(&h[..16]))
}

/// Opens a relay notice under the watch's `K_notify` (8.3; also the
/// inbox notices of `missed_alerts`). Records nothing.
#[must_use]
pub fn open_notice_with(
    file: &state::PushFile,
    store: &dyn PushKeyStore,
    handle: &[u8; 16],
    sealed: &[u8],
    now_ms: u64,
) -> Option<NotificationContent> {
    let h = hex_encode(handle);
    let mut keys = notify_keys(file, store, Some(&h));
    if keys.is_empty() {
        // A watch granted before the index learnt its handle.
        keys = notify_keys(file, store, None);
    }
    for (i, k) in keys {
        let Some(n) = open_notice(&NotifyKey::from_bytes(*k), handle, sealed) else {
            continue;
        };
        let host = &file.hosts[i];
        let kind = match n.kind {
            crabitty_relay_client::NoticeKind::Unreachable => "host.unreachable",
            crabitty_relay_client::NoticeKind::Recovered => "host.recovered",
        };
        return Some(NotificationContent {
            host: host.id.clone(),
            host_name: crabitty_relay_client::notice::sanitise(&host.name),
            kind: kind.to_owned(),
            headline: headline(kind).to_owned(),
            session: None,
            title: n.host.label,
            at_ms: now_ms,
            event_id: notice_id(sealed),
            collapse: Some(h),
        });
    }
    None
}

/// [`crate::open_push`] for a state directory given as a path.
pub fn open_push_at(dir: &Path, store: &dyn PushKeyStore, payload: &[u8], now_ms: u64) -> PushOpen {
    let Some(delivery) = PushDelivery::parse(payload) else {
        return PushOpen::Unreadable;
    };
    let Ok(file) = state::PushFile::load(dir) else {
        return PushOpen::Unreadable;
    };
    match delivery {
        PushDelivery::Payload(sealed) => open_sealed(dir, &file, store, &sealed, now_ms),
        PushDelivery::Notice { handle, sealed } => {
            match open_notice_with(&file, store, &handle, &sealed, now_ms) {
                Some(c) => {
                    let id = c.event_id.clone();
                    record_notice(dir, &id, now_ms, now_ms, c)
                }
                None => PushOpen::Unreadable,
            }
        }
    }
}

/// Decrypts a Web Push body with the stored Web Push keys; the inner
/// payload `P` (the record's plaintext is the ASCII of `h`).
#[must_use]
pub fn webpush_payload(store: &dyn PushKeyStore, body: &[u8]) -> Option<Vec<u8>> {
    let private = stored::<32>(store, &push_service(), WEBPUSH_PRIVATE)?;
    let auth = stored::<{ webpush::AUTH_LEN }>(store, &push_service(), WEBPUSH_AUTH)?;
    let plain = webpush::decrypt(&private, &auth, body)?;
    let h = std::str::from_utf8(&plain).ok()?;
    decode_field(h.to_owned())
}

/// See [`crate::open_push`].
pub fn open_push(
    state_dir: String,
    store: Arc<dyn PushKeyStore>,
    payload: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    open_push_at(Path::new(&state_dir), &*store, &payload, now_ms)
}

/// See [`crate::open_webpush`].
pub fn open_webpush(
    state_dir: String,
    store: Arc<dyn PushKeyStore>,
    body: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    match webpush_payload(&*store, &body) {
        Some(p) => open_push_at(Path::new(&state_dir), &*store, &p, now_ms),
        None => PushOpen::Unreadable,
    }
}

/// See [`crate::decode_field`]: strict base64url without padding, at most
/// [`MAX_FIELD`] characters.
pub fn decode_field(h: String) -> Option<Vec<u8>> {
    if h.is_empty() || h.len() > MAX_FIELD {
        return None;
    }
    b64_decode(&h)
}

#[cfg(test)]
mod tests;
