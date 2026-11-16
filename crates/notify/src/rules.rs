//! Rules (spec 13.1, 13.2). WP-0 skeleton; WP-NOTIFY implements.

use std::time::SystemTime;

use crate::{Delivery, Event};

/// What the daemon (or the GUI, for local panes) knows when an event is
/// evaluated (spec 12.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Facts {
    /// A following read-write client is focused and shows the pane.
    pub session_focused: bool,
    /// Some client shows the pane.
    pub pane_visible: bool,
    /// A client is attached to the event's session.
    pub client_attached: bool,
    /// A client is connected to this daemon.
    pub app_running: bool,
    /// Minimum idle minutes over attached clients; `None`: infinite (none
    /// attached).
    pub idle_minutes: Option<u32>,
}

/// A problem found while loading rules (shown in the settings screen).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// The rule, channel or trigger it concerns (its `name`), if any.
    pub item: Option<String>,
    /// What is wrong.
    pub message: String,
}

/// Per-rule (and pane or host) cooldown state (spec 13.1).
#[derive(Clone, Debug, Default)]
pub struct Cooldowns {
    _skeleton: (),
}

/// A parsed rule set.
#[derive(Clone, Debug, Default)]
pub struct RuleSet {
    _skeleton: (),
}

impl RuleSet {
    /// Parses `[notify]` (its `rule`, `channel` and `trigger` arrays as a
    /// raw table, spec 21). Invalid entries are reported and left out.
    ///
    /// WP-0 skeleton: an empty set and one diagnostic (WP-NOTIFY).
    #[must_use]
    pub fn load(t: &toml::Table) -> (Self, Vec<Diagnostic>) {
        let _ = t;
        (
            Self::default(),
            vec![Diagnostic {
                item: None,
                message: "notification rules are not implemented yet".into(),
            }],
        )
    }

    /// The deliveries an event causes, in rule order, honouring cooldowns.
    ///
    /// WP-0 skeleton: none (WP-NOTIFY).
    #[must_use]
    pub fn evaluate(
        &self,
        e: &Event,
        f: &Facts,
        now: SystemTime,
        cd: &mut Cooldowns,
    ) -> Vec<Delivery> {
        let _ = (e, f, now, cd);
        Vec::new()
    }
}
