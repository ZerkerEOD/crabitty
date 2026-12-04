//! The API 1.1 interfaces (WIT world `plugin-ext`; remote-sessions spec 16
//! and plugins spec 12.2.1). Each is re-exported at the crate root as its
//! own module. A host that does not implement one of them refuses the
//! component when it calls it (link error at instantiation), so check
//! [`crate::Activation::api_version`] or declare the matching manifest
//! entries.

/// The event bus (WIT interface `events2`): the events notification rules
/// see, as the JSON envelope of remote-sessions spec 12.1. Batches arrive
/// through [`crate::Plugin::on_bus_events`].
pub mod bus {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::events2 as wit;

    pub use crate::generated::exports::crabitty::plugin::events2_guest::BusEvent;

    /// Replaces the subscription with these type patterns (`command.*`,
    /// `plugin:<id>/*`, `bell`; at most 32; empty stops it). Capability:
    /// `events.read:<pattern>` covering each pattern (high risk for
    /// `command.*` and `output.*`).
    pub fn subscribe(patterns: &[&str]) -> Result<()> {
        let owned: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
        r(wit::subscribe(&owned))
    }

    /// Raises `plugin:<this plugin's id>/<name>` with `data_json` (a JSON
    /// object of at most 4 KiB) as its data; returns the event id. At most
    /// 10 per second. Capability: `events.emit`.
    pub fn emit(name: &str, data_json: &str) -> Result<String> {
        r(wit::emit(name, data_json))
    }
}

/// Hook calls (WIT interfaces `hooks` and `hooks-guest`; remote-sessions
/// spec 16.3). A program ran `<launcher> hook <plugin-id> <name> ...`;
/// [`crate::Plugin::on_hook`] answers at once or returns
/// [`HookReply::Pending`] and answers later with [`reply`] or [`release`].
/// Session daemon only; only hooks the manifest declares (`[[hook]]`).
pub mod hooks {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::hooks as wit;

    pub use crate::generated::exports::crabitty::plugin::hooks_guest::{HookCall, HookReply};

    /// Answers a pending call: `reply` is the hook program's standard
    /// output (at most 1 MiB). `gone` after the hook's timeout.
    pub fn reply(call_id: u64, reply: impl AsRef<[u8]>) -> Result<()> {
        r(wit::reply(call_id, reply.as_ref()))
    }

    /// Ends a pending call with no decision.
    pub fn release(call_id: u64) {
        wit::release(call_id);
    }
}

/// Plugin channels (WIT interfaces `channels` and `channels-guest`;
/// remote-sessions spec 6.12): opaque messages (at most 64 KiB) between a
/// plugin in a session daemon and the clients attached to it. Events
/// arrive through [`crate::Plugin::on_channel`].
pub mod channels {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::channels as wit;

    pub use crate::generated::exports::crabitty::plugin::channels_guest::{
        ChannelEvent, ChannelOpened, ClientRole, CloseReason,
    };

    /// Sends a message (`limited` while the channel's credit is used up,
    /// `gone` once it closed).
    pub fn send(chan: u64, data: impl AsRef<[u8]>) -> Result<()> {
        r(wit::send(chan, data.as_ref()))
    }

    /// Closes a channel.
    pub fn close(chan: u64) {
        wit::close(chan);
    }

    /// GUI side: opens channel `name` of daemon plugin `plugin` in an
    /// attached session ([`crate::sessions::list`]). Capability: a
    /// `[[channel]]` entry naming that plugin and channel.
    pub fn open(session: u64, plugin: &str, name: &str) -> Result<u64> {
        r(wit::open(session, plugin, name))
    }
}

/// Notification channel kinds (WIT interface `notify-channel`;
/// remote-sessions spec 14): implement [`crate::Plugin::validate_channel`]
/// and [`crate::Plugin::deliver`] for the kinds the manifest declares
/// (`[[channel_kind]]`).
pub mod notify {
    use crate::generated::exports::crabitty::plugin::notify_channel as wit;

    pub use wit::{Delivered, DeliveryError};

    /// One delivery of one event to one configured channel (the WIT
    /// record `delivery`). Its `Debug` leaves the secret and the text out,
    /// so logging a delivery never leaks the channel's token.
    #[derive(Clone, PartialEq, Eq)]
    pub struct Delivery {
        /// The event's id (ULID): the same on every retry.
        pub event_id: String,
        /// The configured channel's name.
        pub channel: String,
        /// Its kind (one of the manifest's `[[channel_kind]]` ids).
        pub kind: String,
        /// `[notify.channel.options]` as a JSON object.
        pub options_json: String,
        /// The secret the channel names, resolved by the core; never log
        /// it.
        pub secret: Option<String>,
        /// The rendered text (untrusted: never render it as markup).
        pub text: String,
        /// The spec 12.1 envelope as JSON.
        pub envelope_json: String,
        /// 1 for the first attempt.
        pub attempt: u32,
    }

    impl core::fmt::Debug for Delivery {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("Delivery")
                .field("event_id", &self.event_id)
                .field("channel", &self.channel)
                .field("kind", &self.kind)
                .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
                .field("attempt", &self.attempt)
                .finish_non_exhaustive()
        }
    }

    impl From<wit::Delivery> for Delivery {
        fn from(d: wit::Delivery) -> Self {
            Self {
                event_id: d.event_id,
                channel: d.channel,
                kind: d.kind,
                options_json: d.options_json,
                secret: d.secret,
                text: d.text,
                envelope_json: d.envelope_json,
                attempt: d.attempt,
            }
        }
    }

    impl DeliveryError {
        /// A failure the core retries with backoff.
        pub fn retry(message: impl Into<String>) -> Self {
            Self {
                retryable: true,
                message: message.into(),
            }
        }
        /// A failure that retrying cannot fix (bad options, rejected).
        pub fn fatal(message: impl Into<String>) -> Self {
            Self {
                retryable: false,
                message: message.into(),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::Delivery;

        #[test]
        fn debug_never_shows_the_secret() {
            let d = Delivery {
                event_id: "01J".into(),
                channel: "phone".into(),
                kind: "ntfy".into(),
                options_json: "{}".into(),
                secret: Some("tk_SECRET_123".into()),
                text: "body".into(),
                envelope_json: "{}".into(),
                attempt: 1,
            };
            let s = format!("{d:?} {d:#?}");
            assert!(!s.contains("tk_SECRET_123"), "{s}");
            assert!(s.contains("phone") && s.contains("<redacted>"), "{s}");
        }
    }
}

/// Sessions of the session daemon (WIT interface `sessions`): in the daemon
/// its sessions, in the GUI the sessions it is attached to.
pub mod sessions {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::sessions as wit;
    use crate::types::PaneId;

    pub use wit::{Launch, PaneDetails, SessionInfo};

    /// Every session. Capability: `terminal.info`.
    pub fn list() -> Result<Vec<SessionInfo>> {
        r(wit::list_sessions())
    }

    /// A pane with its session, host and (with `terminal.processes`) its
    /// process id. Capability: `terminal.info`.
    pub fn pane_details(pane: PaneId) -> Result<PaneDetails> {
        r(wit::pane_info2(pane))
    }

    pub use crate::generated::crabitty::plugin::sessions3::{Place, ServiceLink, ServicePane};

    /// API 1.4 (WIT interface `sessions3`): where a pane runs. `Here` for a
    /// pane of an ordinary window; for a pane of a session window, the ids
    /// of the session and the pane in the background session service that
    /// runs it, and how the window reaches that service. In the service's
    /// own host, every pane with its own ids. Capability: `terminal.info`.
    pub fn place(pane: PaneId) -> Result<Place> {
        r(crate::generated::crabitty::plugin::sessions3::pane_place(
            pane,
        ))
    }

    /// Opens a new tab in a session running `argv` (never through a shell).
    /// Capability: `pane.open:<executable>`.
    pub fn open_argv(session: u64, argv: &[&str], cwd: Option<&str>) -> Result<PaneId> {
        let launch = Launch::Argv(argv.iter().map(|a| (*a).to_owned()).collect());
        r(wit::open_in_session(session, &launch, cwd))
    }

    /// Opens a new tab in a session with a profile of its host.
    /// Capability: `pane.open`.
    pub fn open_profile(session: u64, profile: &str, cwd: Option<&str>) -> Result<PaneId> {
        r(wit::open_in_session(
            session,
            &Launch::Profile(profile.to_owned()),
            cwd,
        ))
    }

    /// API 1.2 (WIT interface `sessions2`): starts a session on this
    /// computer's session daemon without opening a window; it runs the
    /// program of `profile`, never one the plugin names. The answer is
    /// the session's name. A host that cannot start a session without a
    /// window returns [`crate::Error::Unsupported`]. Capability:
    /// `sessions.create`.
    pub fn create(name: &str, profile: &str, cwd: Option<&str>) -> Result<String> {
        use crate::generated::crabitty::plugin::sessions2;
        r(sessions2::create_session(&sessions2::CreateRequest {
            name: name.to_owned(),
            profile: profile.to_owned(),
            cwd: cwd.map(str::to_owned),
        }))
    }
}

/// Terminal additions of API 1.1 (WIT interfaces `terminal2` and
/// `terminal2-guest`; plugins spec 12.2.1): switching recording of a pane,
/// `command-started` and recording-resize events, losses with their reason
/// and the capability-use summary. Events arrive through
/// [`crate::Plugin::on_terminal_events`].
pub mod terminal2 {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::terminal2 as wit;
    use crate::types::PaneId;

    pub use crate::generated::exports::crabitty::plugin::terminal2_guest::{
        CapabilityUse, CommandStart, Kinds2, LossReason, LostDetail, RecordingResize, TerminalEvent,
    };
    pub use wit::Kinds;

    /// Switches recording of a pane on or off (the pane shows its mark; the
    /// output reaches `events` subscribers of `recording`). Capability:
    /// `terminal.record`.
    pub fn set_recording(pane: PaneId, on: bool) -> Result<()> {
        r(wit::set_recording(pane, on))
    }

    /// Replaces the subscription to the 1.1 kinds for every pane. A kind
    /// without its capability fails the whole call with `denied`.
    pub fn subscribe(kinds: Kinds) -> Result<()> {
        r(wit::subscribe(kinds, None))
    }

    /// Replaces the subscription; the pane-scoped kinds only for `panes`.
    pub fn subscribe_panes(kinds: Kinds, panes: &[PaneId]) -> Result<()> {
        r(wit::subscribe(kinds, Some(panes)))
    }
}
