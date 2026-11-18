//! Foreign traits, implemented by the shells (mobile spec 11.2). Callbacks
//! (`*Events`) arrive on core threads; they must not block nor call a
//! blocking core method synchronously (11.1).

use super::error::PlatformError;
use super::types::{
    AgentSession, ClipboardRequest, ConnState, HardwareLevel, HostAlert, LayoutSummary, LogLevel,
    PermissionOutcome, PermissionRequest, PromptInfo, Rect, SelectionInfo, SyncInfo,
    TranscriptEntry,
};

/// The platform keystore's signer (6.1).
#[uniffi::export(with_foreign)]
pub trait PlatformSigner: Send + Sync {
    /// Creates the P-256 signing key `alias` if absent; returns its SEC1 uncompressed point (65 bytes).
    fn ensure_key(&self, alias: String) -> Result<Vec<u8>, PlatformError>;
    /// ECDSA P-256 with SHA-256 over `message`; DER as the platform returns it.
    fn sign(&self, alias: String, message: Vec<u8>) -> Result<Vec<u8>, PlatformError>;
    /// Deletes the key `alias` (no error when absent).
    fn delete_key(&self, alias: String) -> Result<(), PlatformError>;
    /// Where the key `alias` lives.
    fn hardware_level(&self, alias: String) -> HardwareLevel;
}

/// The platform's secret store (6.2): string values under `(service, name)`.
#[uniffi::export(with_foreign)]
pub trait PlatformKeyStore: Send + Sync {
    /// The value, if any.
    fn get(&self, service: String, name: String) -> Result<Option<String>, PlatformError>;
    /// Stores a value (replacing).
    fn set(&self, service: String, name: String, value: String) -> Result<(), PlatformError>;
    /// Removes a value (no error when absent).
    fn delete(&self, service: String, name: String) -> Result<(), PlatformError>;
    /// Removes every value of `service`; returns how many.
    fn purge(&self, service: String) -> Result<u32, PlatformError>;
}

/// The platform's certificate validation (7.6).
#[uniffi::export(with_foreign)]
pub trait PlatformTrust: Send + Sync {
    /// Validates `chain` (DER, leaf first) for `host` with the platform's trust store and TLS server policy.
    fn verify_chain(&self, host: String, chain: Vec<Vec<u8>>) -> Result<(), PlatformError>;
}

/// Events of the core as a whole.
#[uniffi::export(with_foreign)]
pub trait CoreEvents: Send + Sync {
    /// The host list changed: re-read `hosts()`.
    fn on_hosts_changed(&self);
    /// A warning about one host.
    fn on_host_alert(&self, host: String, alert: HostAlert);
    /// Theme sync status changed.
    fn on_sync(&self, info: SyncInfo);
    /// A redacted log line; shells print it in debug builds only.
    fn on_log(&self, level: LogLevel, message: String);
}

/// Events of one attached session.
#[uniffi::export(with_foreign)]
pub trait TerminalEvents: Send + Sync {
    /// The connection state changed.
    fn on_state(&self, state: ConnState);
    /// The layout changed.
    fn on_layout(&self, layout: LayoutSummary);
    /// The focused pane's title changed.
    fn on_title(&self, title: String);
    /// A bell.
    fn on_bell(&self);
    /// The cursor moved (IME candidate placement).
    fn on_cursor(&self, rect: Rect);
    /// The selection changed (handles to draw): `start` is the left edge
    /// and top of the first selected cell, `end` the right edge and bottom
    /// of the last one, in surface pixels; `None` when cleared.
    fn on_selection(&self, selection: Option<SelectionInfo>);
    /// A program wrote the clipboard (OSC 52) under the policy Ask
    /// (`request.allowed` false: ask, then `allow_clipboard`) or Allow
    /// (`request.allowed` true: write at once, answer nothing); never under
    /// Never.
    fn on_clipboard(&self, request: ClipboardRequest);
    /// A confirm request from the daemon (admin devices only).
    fn on_prompt(&self, prompt: PromptInfo);
    /// The session ended for good.
    fn on_ended(&self, reason: String);
}

/// Events of an agents channel (9).
#[uniffi::export(with_foreign)]
pub trait AgentsEvents: Send + Sync {
    /// The agent sessions.
    fn on_sessions(&self, sessions: Vec<AgentSession>);
    /// Transcript entries of a subscribed session: only entries not
    /// delivered before, oldest first (append them); after `load_more`
    /// the older page comes first in a callback of its own (prepend it).
    /// `more`: older entries exist. Session ids are `<agent>:<id>`.
    fn on_transcript(&self, agent_session: String, entries: Vec<TranscriptEntry>, more: bool);
    /// A permission request.
    fn on_permission(&self, request: PermissionRequest);
    /// A permission request ended.
    fn on_permission_closed(&self, id: String, outcome: PermissionOutcome);
    /// The answer to an operation: `op` is exactly `"decide"` or
    /// `"prompt"`; `message` is the core's own text.
    fn on_result(&self, op: String, ok: bool, message: String);
    /// The channel closed.
    fn on_closed(&self, reason: String);
}
