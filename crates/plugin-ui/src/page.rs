//! The plugins page of the settings window (spec 9.5): one entry per
//! installed plugin with its name, trust, what it is doing, enable
//! switch, permissions (how and when; **Revoke** where a grant can be
//! revoked), problems and the last lines of its log; and the cards the
//! page draws, the parts of one plugin merged into one card ([`cards`]).
//! Enabling and disabling write `plugins.disabled` through the lossless
//! editor (spec 4.8) and tell the bridge at once.

use crabitty_core::plugin_ui::{
    activity_text, background_line, limits, permission_caption, sanitize_line, state_text,
    trust_text,
};
use crabitty_core::plugins::{
    PermissionHow, PluginDetail, PluginState, PluginSummary, StartupBand,
};
use crabitty_core::shown_time::ShownZone;
use crabitty_plugin_api::{Capability, Risk};
use crabitty_plugin_package::grants::{Grant, GrantHow};

use crate::admin::PluginAdmin;
use crate::wording;

/// Log lines shown per plugin.
pub const LOG_LINES: usize = 200;
/// Characters per log line shown.
const LOG_LINE: usize = 400;
/// Characters of a capability code shown (tooltips, the Windows rows).
const CODE: usize = 200;

/// The problem line of a part whose whole is not on the page.
const WHOLE_MISSING: &str = "Says it belongs to another plugin that is not installed.";

/// One grant on the page, from the stored grants (the Windows shell's
/// rows).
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

/// One permission in a card: what the plugin may do, and how it was
/// given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRow {
    /// What it allows, in words (a capability that does not parse is
    /// shown cleaned, as it is).
    pub sentence: String,
    /// How it was given.
    pub caption: String,
    /// The capability code, cleaned: shown only as a tooltip.
    pub tooltip: String,
    /// When a stored consent was given, in local time (`None`: not a
    /// stored consent, or its time is not known).
    pub when: Option<String>,
    /// **Revoke** is offered.
    pub revocable: bool,
    /// The parsed capability (`None` when the code does not parse).
    pub capability: Option<Capability>,
    /// Its risk (`None` when the code does not parse).
    pub risk: Option<Risk>,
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
    /// "Version {version} · {where it comes from}".
    pub trust_line: String,
    /// The badge of an untrusted plugin.
    pub badge: Option<String>,
    /// State in words (the Windows shell's rows).
    pub state: String,
    /// What it is doing, in one line beside the switch.
    pub activity: String,
    /// A quiet second line: it also runs in the background session
    /// service.
    pub background_line: Option<String>,
    /// It runs only in the background session service (not in the
    /// window's plugin host).
    pub background_only: bool,
    /// Not in `plugins.disabled` and not disabled by the host.
    pub enabled: bool,
    /// The indicator is lit for it now.
    pub high_risk_active: bool,
    /// Problems: a failed or unavailable state (when no activity line
    /// says it), and what the host reports.
    pub problems: Vec<String>,
    /// It stopped (crashed, timed out, failed to start, or suspended after
    /// repeated failures): **Restart** is offered (`PluginBridge::resume`,
    /// spec 4.7; "Enable again" for a suspended one). **Disable** is the
    /// enable switch.
    pub restartable: bool,
    /// Stored grants.
    pub grants: Vec<GrantRow>,
    /// Permissions, in manifest order.
    pub permissions: Vec<PermissionRow>,
    /// The last lines of its log, oldest first.
    pub log: Vec<String>,
}

/// One card on the page: a plugin and the plugins that are parts of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginCard {
    /// The plugin the card is named after.
    pub primary: PluginEntry,
    /// Its parts, in the page's order.
    pub parts: Vec<PluginEntry>,
    /// The ids of every member, the primary first.
    pub members: Vec<String>,
}

impl PluginCard {
    /// The primary, then the parts.
    pub fn all(&self) -> impl Iterator<Item = &PluginEntry> {
        std::iter::once(&self.primary).chain(&self.parts)
    }
}

/// How a stored grant was given, as the host would publish it.
fn how_of(g: &Grant, bundled: bool) -> PermissionHow {
    match g.how {
        GrantHow::Declared if bundled => PermissionHow::Bundled,
        GrantHow::Declared => PermissionHow::Declared,
        GrantHow::Install | GrantHow::Individual => PermissionHow::Stored {
            at_ms: (g.at > 0).then(|| g.at.saturating_mul(1000)),
        },
        GrantHow::FirstUse => PermissionHow::AllowedThisSession,
    }
}

/// A permission's row from its code (as the manifest writes it).
fn permission_row(
    code: &str,
    how: &PermissionHow,
    revocable: bool,
    zone: &ShownZone,
) -> PermissionRow {
    let tooltip = sanitize_line(code, CODE);
    let capability = Capability::parse(code).ok();
    PermissionRow {
        sentence: capability
            .as_ref()
            .map_or_else(|| tooltip.clone(), wording::describe),
        caption: permission_caption(how),
        when: match how {
            PermissionHow::Stored { at_ms: Some(ms) } => zone.text_ms(*ms),
            _ => None,
        },
        revocable: revocable && capability.is_some(),
        risk: capability.as_ref().map(Capability::risk),
        capability,
        tooltip,
    }
}

/// The detail of a plugin the bridge published none for: it runs in the
/// window and nothing but start-up starts it.
fn placeholder(id: &str) -> PluginDetail {
    PluginDetail {
        id: id.to_owned(),
        part_of: None,
        gui: true,
        daemon: false,
        starts: Vec::new(),
        at_startup: StartupBand::NotAtStartup,
        ran_this_session: false,
        startup_pending: false,
        permissions: Vec::new(),
        problems: Vec::new(),
    }
}

/// The page's entries, in the bridge's order, without the host's details
/// (the Windows shell). `disabled` is the configuration's
/// `plugins.disabled`. Grant times are in the machine's own zone.
pub fn entries(
    plugins: &[PluginSummary],
    disabled: &[String],
    admin: &dyn PluginAdmin,
) -> Vec<PluginEntry> {
    entries_in(plugins, &[], disabled, admin, &ShownZone::machine())
}

/// [`entries`] with the host's details (`Contributions::details`, matched
/// by id): what each plugin is doing and its permissions as the host
/// holds them.
pub fn entries_with(
    plugins: &[PluginSummary],
    details: &[PluginDetail],
    disabled: &[String],
    admin: &dyn PluginAdmin,
) -> Vec<PluginEntry> {
    entries_in(plugins, details, disabled, admin, &ShownZone::machine())
}

/// [`entries_with`] with times in `zone`.
pub fn entries_in(
    plugins: &[PluginSummary],
    details: &[PluginDetail],
    disabled: &[String],
    admin: &dyn PluginAdmin,
    zone: &ShownZone,
) -> Vec<PluginEntry> {
    plugins
        .iter()
        .map(|p| {
            entry(
                p,
                details.iter().find(|d| d.id == p.id),
                disabled,
                admin,
                zone,
            )
        })
        .collect()
}

fn entry(
    p: &PluginSummary,
    detail: Option<&PluginDetail>,
    disabled: &[String],
    admin: &dyn PluginAdmin,
    zone: &ShownZone,
) -> PluginEntry {
    let bundled = p.trust == "bundled";
    let stored = admin.grants(&p.id);
    let mut problems = Vec::new();
    // With a detail the activity line says why it stopped or cannot start.
    if detail.is_none()
        && matches!(
            p.state,
            PluginState::Failed(_) | PluginState::Unavailable(_)
        )
    {
        problems.push(state_text(&p.state));
    }
    problems.extend(
        admin
            .problems(&p.id)
            .iter()
            .map(|s| sanitize_line(s, limits::HELP)),
    );
    let permissions = match detail {
        Some(d) => {
            problems.extend(d.problems.iter().map(|s| sanitize_line(s, limits::HELP)));
            d.permissions
                .iter()
                .map(|x| permission_row(&x.capability, &x.how, x.revocable, zone))
                .collect()
        }
        None => stored
            .iter()
            .map(|g| {
                permission_row(
                    &g.capability.to_string(),
                    &how_of(g, bundled),
                    g.how != GrantHow::Declared,
                    zone,
                )
            })
            .collect(),
    };
    let grants = stored
        .into_iter()
        .map(|g| GrantRow {
            code: sanitize_line(&g.capability.to_string(), CODE),
            text: wording::describe(&g.capability),
            how: permission_caption(&how_of(&g, bundled)),
            when: zone
                .text(g.at)
                .unwrap_or_else(|| "an unknown time".to_owned()),
            risk: g.capability.risk(),
            revocable: g.how != GrantHow::Declared,
            capability: g.capability,
        })
        .collect();
    let fallback;
    let d = match detail {
        Some(d) => d,
        None => {
            fallback = placeholder(&p.id);
            &fallback
        }
    };
    let name = sanitize_line(&p.name, limits::NAME);
    let version = sanitize_line(&p.version, 32);
    PluginEntry {
        id: p.id.clone(),
        name: if name.is_empty() { p.id.clone() } else { name },
        trust_line: format!("Version {version} \u{b7} {}", trust_text(p)),
        version,
        trust: p.trust.to_owned(),
        badge: p.untrusted.then(|| p.trust.to_owned()),
        state: state_text(&p.state),
        activity: activity_text(p, d),
        background_line: background_line(d),
        background_only: d.daemon && !d.gui,
        enabled: !disabled.iter().any(|x| x == &p.id) && p.state != PluginState::Disabled,
        high_risk_active: p.high_risk_active,
        restartable: matches!(p.state, PluginState::Failed(_)),
        problems,
        grants,
        permissions,
        log: admin
            .log_tail(&p.id, LOG_LINES)
            .iter()
            .map(|l| sanitize_line(l, LOG_LINE))
            .collect(),
    }
}

/// The page's cards: each entry whose detail says it is a part of
/// another entry (one that is not itself a part) goes into that entry's
/// card; every other entry has a card of its own. Cards keep the order
/// of their primaries, parts the order of the entries. A part whose whole
/// is not among the entries gets its own card and a problem line (the
/// host normally refuses such a part itself and says so).
pub fn cards(entries: Vec<PluginEntry>, details: &[PluginDetail]) -> Vec<PluginCard> {
    let part_of = |id: &str| {
        details
            .iter()
            .find(|d| d.id == id)
            .and_then(|d| d.part_of.as_deref())
    };
    // The whole each entry belongs to (`None`: it is a primary).
    let wholes: Vec<Option<String>> = entries
        .iter()
        .map(|e| {
            part_of(&e.id)
                .filter(|w| *w != e.id)
                .filter(|w| entries.iter().any(|x| x.id == *w) && part_of(w).is_none())
                .map(str::to_owned)
        })
        .collect();
    let ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    let mut out: Vec<PluginCard> = Vec::new();
    let mut parts: Vec<(String, PluginEntry)> = Vec::new();
    for (mut e, whole) in entries.into_iter().zip(wholes) {
        match whole {
            Some(w) => parts.push((w, e)),
            None => {
                let missing = part_of(&e.id).is_some_and(|w| !ids.iter().any(|i| i == w));
                if missing && !e.problems.iter().any(|p| p == WHOLE_MISSING) {
                    e.problems.push(WHOLE_MISSING.to_owned());
                }
                out.push(PluginCard {
                    members: vec![e.id.clone()],
                    primary: e,
                    parts: Vec::new(),
                });
            }
        }
    }
    for (w, e) in parts {
        if let Some(c) = out.iter_mut().find(|c| c.primary.id == w) {
            c.members.push(e.id.clone());
            c.parts.push(e);
        }
    }
    out
}

/// `plugins.disabled` after switching `plugin` on or off (order kept,
/// no duplicates).
pub fn disabled_after(disabled: &[String], plugin: &str, enabled: bool) -> Vec<String> {
    disabled_after_all(disabled, &[plugin.to_owned()], enabled)
}

/// `plugins.disabled` after switching every one of `plugins` on or off
/// (the members of a card; order kept, no duplicates).
pub fn disabled_after_all(disabled: &[String], plugins: &[String], enabled: bool) -> Vec<String> {
    let mut out: Vec<String> = disabled
        .iter()
        .filter(|d| !plugins.contains(d))
        .cloned()
        .collect();
    if !enabled {
        for p in plugins {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::MemoryAdmin;
    use crabitty_core::plugins::Permission;
    use crabitty_core::shown_time::Zone;
    use crabitty_plugin_api::PluginId;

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

    fn named(id: &str, name: &str, state: PluginState) -> PluginSummary {
        PluginSummary {
            name: name.into(),
            ..summary(id, state, false)
        }
    }

    fn detail(id: &str, part_of: Option<&str>, gui: bool, daemon: bool) -> PluginDetail {
        PluginDetail {
            part_of: part_of.map(str::to_owned),
            gui,
            daemon,
            ..placeholder(id)
        }
    }

    fn permission(code: &str, how: PermissionHow) -> Permission {
        Permission {
            capability: code.into(),
            how,
            revocable: matches!(how, PermissionHow::Stored { .. }),
        }
    }

    fn ids(c: &PluginCard) -> Vec<&str> {
        c.members.iter().map(String::as_str).collect()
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
        let e = entries_in(&plugins, &[], &disabled, &admin, &ShownZone::unread());
        let local = Zone::fixed(3600);
        let here = entries_in(&plugins, &[], &disabled, &admin, &ShownZone::of(local));
        assert_eq!(here[0].grants[0].when, "2026-11-16 10:30");
        assert_eq!(e[0].name, "dev.example.a");
        assert_eq!(e[0].badge.as_deref(), Some("unsigned"));
        assert_eq!(e[0].trust_line, "Version 0.1.0 \u{b7} Not signed");
        assert_eq!(
            e[1].trust_line,
            format!(
                "Version 0.1.0 \u{b7} Comes with {}",
                crabitty_brand::PRODUCT_NAME
            )
        );
        assert_eq!(e[0].problems, ["Stopped: trap", "Ctrl+K is taken"]);
        assert_eq!(e[0].grants[0].code, "scrollback.read");
        assert_eq!(e[0].grants[0].when, "2026-11-16 09:30 UTC");
        assert_eq!(e[0].grants[0].how, "Allowed when installed");
        assert_eq!(e[0].grants[1].how, "Allowed by its declaration");
        assert!(e[0].grants[0].revocable);
        assert!(!e[0].grants[1].revocable);
        assert_eq!(e[0].log, ["[31mstarted"]);
        assert!(e[0].enabled);
        assert!(!e[1].enabled, "listed in plugins.disabled");
        assert!(e[0].restartable, "stopped: Restart is offered");
        assert!(!e[1].restartable);
        assert!(e[1].badge.is_none());
        // What it is doing, beside the switch.
        assert_eq!(e[0].activity, "Stopped: trap");
        assert_eq!(e[1].activity, "Running");
        assert_eq!(e[0].background_line, None);
        // Without the host's details, the permissions are the stored
        // grants, worded.
        let p = &e[0].permissions;
        assert_eq!(p.len(), 2);
        assert_eq!(
            p[0].sentence,
            wording::describe(&Capability::ScrollbackRead)
        );
        assert_eq!(p[0].caption, "Allowed when installed");
        assert_eq!(p[0].tooltip, "scrollback.read");
        assert_eq!(p[0].when.as_deref(), Some("2026-11-16 09:30 UTC"));
        assert!(p[0].revocable);
        assert_eq!(p[0].risk, Some(Risk::High));
        assert_eq!(p[1].caption, "Allowed by its declaration");
        assert_eq!(p[1].when, None);
        assert!(!p[1].revocable);
        assert!(e[1].permissions.is_empty());
        // With them: the host's permissions, its problem sentences after
        // the admin's, and the reason it stopped said once (the activity
        // line says it).
        let mut d = detail("dev.example.a", None, true, true);
        d.permissions = vec![permission("ui.status", PermissionHow::Declared)];
        d.problems = vec!["Says it belongs to another plugin that is not installed.".into()];
        let w = entries_in(&plugins, &[d], &disabled, &admin, &ShownZone::unread());
        assert_eq!(w[0].activity, "Stopped: trap");
        assert_eq!(
            w[0].problems,
            [
                "Ctrl+K is taken",
                "Says it belongs to another plugin that is not installed."
            ]
        );
        assert_eq!(w[0].permissions.len(), 1);
        assert_eq!(w[0].permissions[0].tooltip, "ui.status");
        assert_eq!(
            w[0].background_line.as_deref(),
            Some("Also runs in the background session service, for your sessions.")
        );
        // The stored grants stay for the Windows rows.
        assert_eq!(w[0].grants.len(), 2);
    }

    #[test]
    fn parts_merge_into_their_primary_card() {
        let admin = MemoryAdmin::default();
        let unavailable = PluginState::Unavailable("runs only in session daemons".into());
        // The part is listed before its whole: the card still takes the
        // whole's place and name.
        let plugins = [
            named("dev.example.agents", "Agents", unavailable),
            named("dev.example.other", "Other", PluginState::Active),
            named("dev.example.agents-ui", "Agents", PluginState::Active),
        ];
        let details = [
            detail(
                "dev.example.agents",
                Some("dev.example.agents-ui"),
                false,
                true,
            ),
            detail("dev.example.other", None, true, false),
            detail("dev.example.agents-ui", None, true, false),
        ];
        let e = entries_in(&plugins, &details, &[], &admin, &ShownZone::unread());
        let c = cards(e, &details);
        assert_eq!(c.len(), 2);
        assert_eq!(ids(&c[0]), ["dev.example.other"]);
        assert_eq!(ids(&c[1]), ["dev.example.agents-ui", "dev.example.agents"]);
        assert_eq!(c[1].primary.name, "Agents");
        assert_eq!(c[1].primary.activity, "Running");
        assert_eq!(c[1].parts.len(), 1);
        assert_eq!(
            c[1].parts[0].activity,
            "Runs in the background session service"
        );
        assert!(c[1].parts[0].background_only);
        assert!(!c[1].primary.background_only);
        assert!(
            c[1].parts[0].problems.is_empty(),
            "running only in the daemon is not a problem"
        );
        assert_eq!(c[1].all().count(), 2);
        // The switch covers every member, in one edit.
        let d = vec!["x.y.z".to_owned(), "dev.example.agents".to_owned()];
        assert_eq!(
            disabled_after_all(&d, &c[1].members, false),
            ["x.y.z", "dev.example.agents-ui", "dev.example.agents"]
        );
        assert_eq!(disabled_after_all(&d, &c[1].members, true), ["x.y.z"]);
    }

    #[test]
    fn a_part_without_its_whole_gets_its_own_card_and_a_problem() {
        let admin = MemoryAdmin::default();
        let plugins = [
            named("dev.example.a", "A", PluginState::Active),
            named("dev.example.b", "B", PluginState::Active),
            named("dev.example.c", "C", PluginState::Active),
            named("dev.example.d", "D", PluginState::Active),
        ];
        // a: the host refused its part_of and said why; b: names a plugin
        // that is not on the page; c: a part of b, which is itself a part;
        // d: names itself.
        let mut a = detail("dev.example.a", None, true, false);
        a.problems = vec![WHOLE_MISSING.into()];
        let details = [
            a,
            detail("dev.example.b", Some("dev.example.gone"), true, false),
            detail("dev.example.c", Some("dev.example.b"), true, false),
            detail("dev.example.d", Some("dev.example.d"), true, false),
        ];
        let e = entries_in(&plugins, &details, &[], &admin, &ShownZone::unread());
        let c = cards(e, &details);
        assert_eq!(c.len(), 4, "every one has a card of its own");
        for card in &c {
            assert!(card.parts.is_empty());
        }
        assert_eq!(c[0].primary.problems, [WHOLE_MISSING], "said once");
        assert_eq!(c[1].primary.problems, [WHOLE_MISSING]);
        assert!(
            c[2].primary.problems.is_empty(),
            "its whole is installed; the host says why it is not a part"
        );
        assert!(c[3].primary.problems.is_empty());
    }

    #[test]
    fn bundled_permissions_are_listed_not_revocable() {
        let admin = MemoryAdmin::default();
        let plugins = [named("dev.example.a", "A", PluginState::Active)];
        let mut d = detail("dev.example.a", None, true, false);
        d.permissions = vec![
            permission("terminal.info", PermissionHow::Bundled),
            permission("pty.write:any", PermissionHow::Bundled),
        ];
        let e = entries_in(&plugins, &[d], &[], &admin, &ShownZone::unread());
        let p = &e[0].permissions;
        assert_eq!(p.len(), 2);
        let comes = format!("Comes with {}", crabitty_brand::PRODUCT_NAME);
        for (row, code) in p.iter().zip(["terminal.info", "pty.write:any"]) {
            assert_eq!(row.caption, comes);
            assert!(!row.revocable, "{code}");
            assert_eq!(row.when, None);
            assert_eq!(row.tooltip, code);
            let cap = Capability::parse(code).unwrap();
            assert_eq!(row.sentence, wording::describe(&cap));
            assert_eq!(row.capability.as_ref(), Some(&cap));
        }
        assert_eq!(p[1].risk, Some(Risk::High));
        // Nothing declared: no rows (the card says "Needs no
        // permissions.").
        let none = entries_in(
            &plugins,
            &[detail("dev.example.a", None, true, false)],
            &[],
            &admin,
            &ShownZone::unread(),
        );
        assert!(none[0].permissions.is_empty());
    }

    #[test]
    fn a_stored_consent_shows_when_and_can_be_revoked() {
        let admin = MemoryAdmin::default();
        let plugins = [summary("dev.example.a", PluginState::Active, true)];
        let mut d = detail("dev.example.a", None, true, false);
        d.permissions = vec![
            permission(
                "scrollback.read",
                PermissionHow::Stored {
                    at_ms: Some(1_794_821_400_000),
                },
            ),
            permission("clipboard.read", PermissionHow::Stored { at_ms: None }),
            permission("ui.notify", PermissionHow::AsksFirst),
            permission(
                "not a capability\u{202E}",
                PermissionHow::Stored { at_ms: None },
            ),
        ];
        let e = entries_in(
            &plugins,
            &[d],
            &[],
            &admin,
            &ShownZone::of(Zone::fixed(3600)),
        );
        let p = &e[0].permissions;
        assert_eq!(p[0].caption, "Allowed when installed");
        assert_eq!(p[0].when.as_deref(), Some("2026-11-16 10:30"));
        assert!(p[0].revocable);
        assert_eq!(p[0].capability, Some(Capability::ScrollbackRead));
        assert_eq!(p[1].when, None, "time not known");
        assert!(p[1].revocable);
        assert_eq!(p[2].caption, "Asks the first time");
        assert!(!p[2].revocable);
        // A code that does not parse is shown cleaned, as it is, and
        // cannot be revoked from here.
        assert_eq!(p[3].sentence, "not a capability");
        assert_eq!(p[3].tooltip, "not a capability");
        assert_eq!(p[3].capability, None);
        assert_eq!(p[3].risk, None);
        assert!(!p[3].revocable);
    }

    /// Every bundled manifest, as the install lays them out.
    const BUNDLED: [&str; 7] = [
        include_str!("../../../plugins/agents/plugin.toml"),
        include_str!("../../../plugins/agents-ui/pkg/plugin.toml"),
        include_str!("../../../plugins/audit-log/plugin.toml"),
        include_str!("../../../plugins/layouts/plugin.toml"),
        include_str!("../../../plugins/notify-channels/plugin.toml"),
        include_str!("../../../plugins/notify-email/plugin.toml"),
        include_str!("../../../plugins/ssh-manager/plugin.toml"),
    ];

    /// `code` in `text` as a word of its own (not inside a file path such
    /// as `~/.1password/agent.sock`).
    fn has_code(text: &str, code: &str) -> bool {
        text.match_indices(code).any(|(at, _)| {
            !text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || "/.-_~".contains(c))
        })
    }

    #[test]
    fn the_card_text_has_no_identifiers() {
        use crabitty_plugin_api::Manifest;
        use crabitty_plugin_api::manifest::HostKind;
        let admin = MemoryAdmin::default();
        let manifests: Vec<Manifest> = BUNDLED
            .iter()
            .map(|t| Manifest::parse(t.as_bytes()).expect("bundled manifest"))
            .collect();
        let mut plugins = Vec::new();
        let mut details = Vec::new();
        let mut codes = Vec::new();
        for m in &manifests {
            let id = m.id.to_string();
            let gui = m.hosts.contains(&HostKind::Gui);
            let daemon = m.hosts.contains(&HostKind::Daemon);
            let state = if gui {
                PluginState::Active
            } else {
                PluginState::Unavailable("runs only in session daemons".into())
            };
            plugins.push(named(&id, &m.name, state));
            let mut d = detail(&id, m.part_of.as_ref().map(PluginId::as_str), gui, daemon);
            d.permissions = m
                .capabilities
                .iter()
                .map(|c| permission(&c.to_string(), PermissionHow::Bundled))
                .collect();
            codes.extend(m.capabilities.iter().map(ToString::to_string));
            details.push(d);
        }
        let e = entries_in(&plugins, &details, &[], &admin, &ShownZone::unread());
        let c = cards(e, &details);
        assert_eq!(
            c.len(),
            manifests.len() - 1,
            "the two halves of Agents share one card"
        );
        for card in &c {
            let mut text = vec![card.primary.name.clone(), card.primary.trust_line.clone()];
            for e in card.all() {
                text.push(e.activity.clone());
                text.extend(e.background_line.clone());
                text.extend(e.problems.iter().cloned());
                for p in &e.permissions {
                    text.push(p.sentence.clone());
                    text.push(p.caption.clone());
                    text.extend(p.when.clone());
                }
            }
            for t in &text {
                assert!(!t.contains("io."), "an identifier in {t:?}");
                for code in &codes {
                    assert!(!has_code(t, code), "the code {code} in {t:?}");
                }
            }
        }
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
        let both = ["a.b.c".to_owned(), "q.r.s".to_owned()];
        assert_eq!(
            disabled_after_all(&d, &both, false),
            ["x.y.z", "a.b.c", "q.r.s"]
        );
        assert_eq!(disabled_after_all(&d, &both, true), ["x.y.z"]);
    }
}
