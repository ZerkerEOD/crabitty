//! Output triggers (spec 13.3). WP-0 skeleton; WP-NOTIFY implements.

/// A completed line matched a trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerMatch {
    /// The trigger's name.
    pub trigger: String,
    /// The matched excerpt (at most 256 B, untrusted).
    pub excerpt: String,
}

/// The compiled `[[notify.trigger]]` entries (at most 32).
#[derive(Clone, Debug, Default)]
pub struct TriggerSet {
    _skeleton: (),
}

impl TriggerSet {
    /// Whether any trigger could apply to a pane of `session_name` (the
    /// pane's IO thread pays one atomic load when none does).
    ///
    /// WP-0 skeleton: never (WP-NOTIFY).
    #[must_use]
    pub fn applies(&self, session_name: &str) -> bool {
        let _ = session_name;
        false
    }

    /// Matches one completed line (SGR stripped, at most 4 KiB).
    ///
    /// WP-0 skeleton: no match (WP-NOTIFY).
    #[must_use]
    pub fn matches(&self, session_name: &str, line: &str) -> Vec<TriggerMatch> {
        let _ = (session_name, line);
        Vec::new()
    }
}
