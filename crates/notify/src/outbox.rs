//! Delivery: the outbox journal and the channel trait (spec 14.1, 14.3).
//! WP-0 skeleton; WP-NOTIFY implements (the daemon's workers, the desktop
//! channel and the `test`/`log` channels are WP-EVENTS').

use std::path::Path;

use crate::Event;

/// How a delivery's text is rendered (spec 14.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Template {
    /// `"<type> · <session>/<pane title> · <host label>"` plus the key
    /// `data` field.
    #[default]
    Short,
    /// `short` plus `cwd` and every `data` field.
    Full,
    /// The 12.1 envelope.
    Json,
}

/// One (event, channel) delivery.
#[derive(Clone, Debug, PartialEq)]
pub struct Delivery {
    /// The event.
    pub event: Event,
    /// The channel's name (`[[notify.channel]] name`).
    pub channel: String,
    /// The channel's kind (`desktop`, `log`, `test`, or a plugin kind).
    pub kind: String,
    /// The rule that matched.
    pub rule: String,
    /// Rendering.
    pub template: Template,
    /// The rule asked for command text (`include_command`).
    pub include_command: bool,
    /// Attempts so far.
    pub attempt: u32,
}

/// Why a delivery failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryError {
    /// Worth retrying (spec 14.3's backoff).
    pub retryable: bool,
    /// For the event log (never contains the secret).
    pub message: String,
}

/// Delivers to one channel kind; implemented by the daemon (built-in kinds
/// and plugin channels through its plugin host) and by the GUI for local
/// rules.
pub trait ChannelSink: Send + Sync {
    /// Delivers; called on a delivery worker with a 10 s budget.
    fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError>;
}

/// The append-only delivery journal (`<state>/sessiond/outbox/`).
#[derive(Debug)]
pub struct Outbox {
    _skeleton: (),
}

impl Outbox {
    /// Opens (or creates) the journal in `dir` and recovers unsettled
    /// deliveries.
    ///
    /// WP-0 skeleton: refused (WP-NOTIFY).
    pub fn open(dir: &Path) -> Result<Self, String> {
        let _ = dir;
        Err("the outbox is not implemented yet".into())
    }
}
