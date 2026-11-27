//! The plugins page of the settings window (spec 9.5): one entry per
//! installed plugin with its trust badge, state, enable switch, grants
//! (how and when; **Revoke**), problems and the last lines of its log.
//! Enabling and disabling write `plugins.disabled` through the lossless
//! editor (spec 4.8) and tell the bridge at once.

use crabitty_core::plugin_ui::{limits, sanitize_line, state_text};
use crabitty_core::plugins::{PluginState, PluginSummary};
use crabitty_core::shown_time::ShownZone;
use crabitty_plugin_api::{Capability, Risk};
use crabitty_plugin_package::grants::GrantHow;

use crate::admin::PluginAdmin;
use crate::wording;

/// Log lines shown per plugin.
pub const LOG_LINES: usize = 200;
/// Characters per log line shown.
const LOG_LINE: usize = 400;

/// One grant on the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantRow {
    /// The capability.
    pub capability: Capability,
    /// Its manifest string.
    pub code: String,
    /// What it allows.
    pub text: String,
    /// How it was given.
    pub how: String,
    /// When, as a person reads it (local time).
    pub when: String,
    /// Its risk.
    pub risk: Risk,
    /// Revoke is offered (declared grants come back with the declaration:
    /// disable the plugin instead).
    pub revocable: bool,
}

/// One installed plugin on the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginEntry {
    /// Id.
    pub id: String,
    /// Name (sanitised).
    pub name: String,
    /// Version.
    pub version: String,
    /// Trust label.
    pub trust: String,
    /// The badge of an untrusted plugin.
    pub badge: Option<String>,
    /// State in words.
    pub state: String,
    /// Not in `plugins.disabled` and not disabled by the host.
    pub enabled: bool,
    /// The indicator is lit for it now.
    pub high_risk_active: bool,
    /// Problems: a failed or unavailable state, and what the host reports.
    pub problems: Vec<String>,
    /// It stopped (crashed, timed out, failed to start, or suspended after
    /// repeated failures): **Restart** is offered (`PluginBridge::resume`,
    /// spec 4.7; "Enable again" for a suspended one). **Disable** is the
    /// enable switch.
    pub restartable: bool,
    /// Grants.
    pub grants: Vec<GrantRow>,
    /// The last lines of its log, oldest first.
    pub log: Vec<String>,
}

fn how_text(how: GrantHow) -> &'static str {
    match how {
        GrantHow::Declared => "Declared (bundled or low risk)",
        GrantHow::Install => "When installed",
        GrantHow::Individual => "Confirmed at install",
        GrantHow::FirstUse => "This session",
    }
}

/// The page's entries, in the bridge's order. `disabled` is the
/// configuration's `plugins.disabled`. Grant times are in the machine's
/// own zone.
pub fn entries(
    plugins: &[PluginSummary],
    disabled: &[String],
    admin: &dyn PluginAdmin,
) -> Vec<PluginEntry> {
    entries_in(plugins, disabled, admin, &ShownZone::machine())
}

/// [`entries`] with grant times in `zone`.
pub fn entries_in(
    plugins: &[PluginSummary],
    disabled: &[String],
    admin: &dyn PluginAdmin,
    zone: &ShownZone,
) -> Vec<PluginEntry> {
    plugins
        .iter()
        .map(|p| {
            let mut problems = Vec::new();
            if matches!(
                p.state,
                PluginState::Failed(_) | PluginState::Unavailable(_)
            ) {
                problems.push(state_text(&p.state));
            }
            problems.extend(
                admin
                    .problems(&p.id)
                    .iter()
                    .map(|s| sanitize_line(s, limits::HELP)),
            );
            let grants = admin
                .grants(&p.id)
                .into_iter()
                .map(|g| GrantRow {
                    code: sanitize_line(&g.capability.to_string(), 200),
                    text: wording::describe(&g.capability),
                    how: how_text(g.how).to_owned(),
                    when: zone
                        .text(g.at)
                        .unwrap_or_else(|| "an unknown time".to_owned()),
                    risk: g.capability.risk(),
                    revocable: g.how != GrantHow::Declared,
                    capability: g.capability,
                })
                .collect();
            let name = sanitize_line(&p.name, limits::NAME);
            PluginEntry {
                id: p.id.clone(),
                name: if name.is_empty() { p.id.clone() } else { name },
                version: sanitize_line(&p.version, 32),
                trust: p.trust.to_owned(),
                badge: p.untrusted.then(|| p.trust.to_owned()),
                state: state_text(&p.state),
                enabled: !disabled.iter().any(|d| d == &p.id) && p.state != PluginState::Disabled,
                high_risk_active: p.high_risk_active,
                restartable: matches!(p.state, PluginState::Failed(_)),
                problems,
                grants,
                log: admin
                    .log_tail(&p.id, LOG_LINES)
                    .iter()
                    .map(|l| sanitize_line(l, LOG_LINE))
                    .collect(),
            }
        })
        .collect()
}

/// `plugins.disabled` after switching `plugin` on or off (order kept,
/// no duplicates).
pub fn disabled_after(disabled: &[String], plugin: &str, enabled: bool) -> Vec<String> {
    let mut out: Vec<String> = disabled.iter().filter(|d| *d != plugin).cloned().collect();
    if !enabled {
        out.push(plugin.to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::MemoryAdmin;
    use crabitty_plugin_api::PluginId;
    use crabitty_plugin_package::grants::Grant;

    fn summary(id: &str, state: PluginState, untrusted: bool) -> PluginSummary {
        PluginSummary {
            id: id.into(),
            name: format!("{id}\u{202E}"),
            version: "0.1.0".into(),
            trust: if untrusted { "unsigned" } else { "bundled" },
            untrusted,
            state,
            high_risk_active: false,
            high_risk_capability: None,
        }
    }

    #[test]
    fn entries_show_trust_state_grants_problems_and_log() {
        let mut admin = MemoryAdmin::default();
        let id = PluginId::parse("dev.example.a").unwrap();
        admin
            .grants
            .plugin
            .entry(id.clone())
            .or_default()
            .push(Grant {
                capability: Capability::ScrollbackRead,
                how: GrantHow::Individual,
                at: 1_794_821_400,
            });
        admin
            .grants
            .plugin
            .entry(id.clone())
            .or_default()
            .push(Grant {
                capability: Capability::UiStatus,
                how: GrantHow::Declared,
                at: 0,
            });
        admin
            .logs
            .insert("dev.example.a".into(), vec!["\x1b[31mstarted".into()]);
        admin
            .problems
            .insert("dev.example.a".into(), vec!["Ctrl+K is taken".into()]);
        let plugins = [
            summary("dev.example.a", PluginState::Failed("trap".into()), true),
            summary("dev.example.b", PluginState::Active, false),
        ];
        let disabled = ["dev.example.b".to_owned()];
        // Grant times in UTC, named, as when the machine's zone cannot be
        // read; in a zone that was read, local time without a name.
        let e = entries_in(&plugins, &disabled, &admin, &ShownZone::unread());
        let local = crabitty_core::shown_time::Zone::fixed(3600);
        let here = entries_in(&plugins, &disabled, &admin, &ShownZone::of(local));
        assert_eq!(here[0].grants[0].when, "2026-11-16 10:30");
        assert_eq!(e[0].name, "dev.example.a");
        assert_eq!(e[0].badge.as_deref(), Some("unsigned"));
        assert_eq!(e[0].problems, ["Stopped: trap", "Ctrl+K is taken"]);
        assert_eq!(e[0].grants[0].code, "scrollback.read");
        assert_eq!(e[0].grants[0].when, "2026-11-16 09:30 UTC");
        assert!(e[0].grants[0].revocable);
        assert!(!e[0].grants[1].revocable);
        assert_eq!(e[0].log, ["[31mstarted"]);
        assert!(e[0].enabled);
        assert!(!e[1].enabled, "listed in plugins.disabled");
        assert!(e[0].restartable, "stopped: Restart is offered");
        assert!(!e[1].restartable);
        assert!(e[1].badge.is_none());
    }

    #[test]
    fn disabled_list_edits() {
        let d = vec!["a.b.c".to_owned(), "x.y.z".to_owned()];
        assert_eq!(disabled_after(&d, "a.b.c", true), ["x.y.z"]);
        assert_eq!(
            disabled_after(&d, "q.r.s", false),
            ["a.b.c", "x.y.z", "q.r.s"]
        );
        assert_eq!(disabled_after(&d, "x.y.z", false), ["a.b.c", "x.y.z"]);
    }
}
