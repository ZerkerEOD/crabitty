//! Wire identifiers (spec 3.4). Complete (WP-0).
//!
//! Every id is daemon-scoped and comes from one counter that never reuses a
//! value within a daemon's life. On the daemon a wire id is the
//! `core::layout` id of the same name (its `.0`); a client maps wire ids to
//! its own process-unique ids.

use serde::{Deserialize, Serialize};

macro_rules! wire_id {
    ($(#[$m:meta])* $name:ident($t:ty)) => {
        $(#[$m])*
        #[derive(
            Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        pub struct $name(pub $t);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

wire_id!(
    /// A session (a GUI window's worth of tabs and tray).
    SessionId(u64)
);
wire_id!(
    /// A tab of a session.
    TabId(u64)
);
wire_id!(
    /// A pane.
    PaneId(u64)
);
wire_id!(
    /// A client connection slot, assigned by the daemon.
    ClientId(u64)
);
wire_id!(
    /// A pane's incarnation: a respawned pane gets a new instance, and a
    /// record stream position (`seq`) is meaningful only within one.
    Instance(u32)
);

/// The daemon's random 64-bit identity for its life (spec 3.4); resume
/// requires the same epoch.
pub type DaemonEpoch = u64;

/// A client-chosen 128-bit secret naming a client slot across reconnects
/// (spec 3.4).
pub type ResumeToken = [u8; 16];

/// A client-chosen id for an intent, echoed in `IntentResult`.
pub type IntentId = u64;

/// A plugin channel, chosen by the opener per connection (spec 6.12).
pub type ChanId = u32;
