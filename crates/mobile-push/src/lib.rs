//! Opening push payloads on a phone (`docs/specs/mobile.md` 8.3, 8.4, 11.3;
//! ADR 0134).
//!
//! The UniFFI interface below is fixed (integration-owned, spec 23.1):
//! Kotlin `<ANDROID_PACKAGE>.push`, Swift `MobilePush`. The iOS
//! Notification Service Extension links only this crate. Every exported
//! function forwards to the same-named function of [`open`] (MPUSH's
//! module); until MPUSH lands they answer `Unreadable` / `None`.

use std::sync::Arc;

uniffi::setup_scaffolding!();

pub mod open;

/// The extension's read-only view of the key store (`K_notify`, the Web
/// Push keys; mobile spec 6.2). Implemented by the shells (the iOS
/// keychain access group, the Android key store) and, in the app process,
/// by the phone core over its `PlatformKeyStore`.
#[uniffi::export(with_foreign)]
pub trait PushKeyStore: Send + Sync {
    /// The value stored under `(service, name)`, if any.
    fn get(&self, service: String, name: String) -> Option<String>;
}

/// What a notification shows (mobile spec 5.7; never command or output
/// text, Phase 6 spec 10.3). Every string is sanitised by the core.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct NotificationContent {
    /// The host: the daemon key id (32 lowercase hex digits).
    pub host: String,
    /// The host's local display name.
    pub host_name: String,
    /// The event kind (`command.finished`, `plugin:agents/permission`, …).
    pub kind: String,
    /// The kind as a sentence ("Command finished").
    pub headline: String,
    /// The session's name, when the event names one.
    pub session: Option<String>,
    /// The title from the host's rule.
    pub title: String,
    /// When the event happened (ms since the epoch).
    pub at_ms: u64,
    /// The event id (duplicate suppression).
    pub event_id: String,
    /// The collapse id (hex), when given.
    pub collapse: Option<String>,
}

/// The result of opening a push (8.3).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PushOpen {
    /// A readable, new event.
    Notification {
        /// What to show.
        content: NotificationContent,
    },
    /// Seen before (push-seen.json).
    Duplicate,
    /// Older than 24 hours.
    Stale,
    /// No key opened it, or it is malformed.
    Unreadable,
}

/// Opens the relay's payload `P` (the sealed event or a dead-man's-switch
/// notice) with the keys under `state_dir`'s `push.json` and `store`
/// (8.3). Writes `push-seen.json` under its lock file (11.3).
#[uniffi::export]
pub fn open_push(
    state_dir: String,
    store: Arc<dyn PushKeyStore>,
    payload: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    open::open_push(state_dir, store, payload, now_ms)
}

/// Decrypts a Web Push body (RFC 8291 `aes128gcm`) with the keys from
/// `MobileCore::webpush_keys`, then opens the inner payload as
/// [`open_push`] does (8.4).
#[uniffi::export]
pub fn open_webpush(
    state_dir: String,
    store: Arc<dyn PushKeyStore>,
    body: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    open::open_webpush(state_dir, store, body, now_ms)
}

/// Decodes the provider field `h` (base64url without padding, 18.5).
#[uniffi::export]
pub fn decode_field(h: String) -> Option<Vec<u8>> {
    open::decode_field(h)
}
