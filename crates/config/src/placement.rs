//! Where a key may live and travel (`docs/specs/supporter-services.md`
//! sections 11.5 and 12):
//!
//! - **Synced or host-only.** Settings sync carries the user file without
//!   the tables that describe this host ([`HOST_ONLY`]): the daemon, its
//!   listener and broker link, the relay, the service addresses, sync
//!   itself and the per-host session tables. The sync client removes them
//!   on upload and keeps the local ones on apply.
//! - **This device only.** Any key may be set in `local.toml` (the
//!   [`Layer::Local`](crate::Layer::Local) layer, above the user file and
//!   below profiles), which is never synced; the settings screen's "this
//!   device only" toggle moves a key there with
//!   [`edit::move_key`](crate::edit::move_key).
//! - **Managed.** A document an administrator's device pushes to a host
//!   may set only the keys in [`MANAGED_KEYS`]; [`parse_managed`] checks
//!   it with the same bounds as the config file.
//!
//! Credentials and keys are never in any of these files (principle 6), so
//! nothing here decides about secrets.

use crate::load::{Diagnostic, Layer, Severity};

/// Tables (and the per-host session tables) that describe this host and
/// are never synced: every key at or below one of these paths.
///
/// Spec 11.5 lists `[sessiond]`, `[relay]`, `[services]`, `[sync]` and
/// `[session.host."…"]`; `[broker]` is added because it is the daemon's
/// own link to the hosted channel (spec 8, "daemon side"): syncing it would
/// register every synced device's daemon with the broker.
pub const HOST_ONLY: &[&str] = &[
    "sessiond",
    "relay",
    "services",
    "sync",
    "broker",
    "session.host",
    // Window restore: its keys describe this machine's desktop.
    "restore",
    // The accounts of this machine that may attach to its sessions: synced,
    // the list would admit the same account names on every other device.
    "sharing",
    // Commands a status bar runs: synced, each would run on every device.
    "status_bar.command",
    // The daemon's own list of commands a bar may run on this host; under
    // `sessiond` already, named so that the rule stays when that changes.
    "sessiond.status_command",
    // Plugins' settings, `[plugin."<id>"]`, that name folders or programs
    // of this machine: where agents may be started from another device
    // (synced, the list would admit the same folders everywhere), the
    // launcher their hooks run, and the folders the Repositories plugin
    // looks in.
    "plugin.io.zerkersec.agents.workspaces",
    "plugin.io.zerkersec.agents.launcher",
    "plugin.io.zerkersec.repositories.folders",
];

/// The keys a managed document may set (spec 12: `[notify]`'s rule,
/// trigger and channel arrays and its scalar keys). `notify.accept_managed`
/// is the host's own decision and is not among them.
pub const MANAGED_KEYS: &[&str] = &[
    "notify.long_command",
    "notify.default_rules",
    "notify.log_text",
    "notify.rule",
    "notify.channel",
    "notify.trigger",
];

/// Whether `path` (a dotted key path, a [`SETTINGS`](crate::SETTINGS)
/// path or below one, such as `session.host.prod1.read_only`, or a key of
/// a plugin's table as `plugin.<plugin id>.<key>`, without quotes) is
/// never synced.
pub fn is_host_only(path: &str) -> bool {
    HOST_ONLY.iter().any(|t| {
        path == *t
            || (path.len() > t.len() && path.starts_with(t) && path.as_bytes()[t.len()] == b'.')
    })
}

/// Whether `path` travels with settings sync (the opposite of
/// [`is_host_only`]).
pub fn is_synced(path: &str) -> bool {
    !is_host_only(path)
}

/// Whether a managed document may set `path` (exactly one of
/// [`MANAGED_KEYS`]).
pub fn is_managed(path: &str) -> bool {
    MANAGED_KEYS.contains(&path)
}

/// Checks a managed document (spec 12): TOML with only [`MANAGED_KEYS`]
/// under `[notify]`, each within the config file's bounds (the same
/// validator, so the same messages with line and column). Returns the
/// document as a table holding only those keys. Any other key, including
/// unknown ones (a warning in the config file), is an error here: the
/// document is refused whole. An empty document is valid (it removes the
/// managed rules). Whether the rules themselves are sound is the notify
/// crate's check (`RuleSet::load`).
pub fn parse_managed(text: &str) -> Result<toml::Table, Vec<Diagnostic>> {
    let loaded = crate::parse_str(text, Layer::Session).map_err(|r| r.diagnostics)?;
    let mut diags: Vec<Diagnostic> = loaded
        .warnings
        .into_iter()
        .map(|mut d| {
            d.severity = Severity::Error;
            d
        })
        .collect();
    let table = crate::edit::parse_table(text).unwrap_or_default();
    let mut out = toml::Table::new();
    let mut leaves = Vec::new();
    collect_leaves("", &table, 0, &mut leaves);
    if leaves.len() >= MAX_LEAVES {
        diags.push(Diagnostic {
            severity: Severity::Error,
            layer: Layer::Session,
            file: None,
            line: 0,
            column: 0,
            message: format!("a managed document has at most {MAX_LEAVES} keys"),
        });
    }
    for (path, value) in leaves {
        if is_managed(&path) {
            if let Some((section, key)) = path.split_once('.')
                && let toml::Value::Table(t) = out
                    .entry(section)
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            {
                t.insert(key.to_owned(), value.clone());
            }
        } else if !diags
            .iter()
            .any(|d| d.message.contains(&format!("`{path}`")))
        {
            diags.push(Diagnostic {
                severity: Severity::Error,
                layer: Layer::Session,
                file: None,
                line: 0,
                column: 0,
                message: format!(
                    "`{}` cannot be set by a managed document; only {} can",
                    clip(&path),
                    MANAGED_KEYS.join(", ")
                ),
            });
        }
    }
    if diags.is_empty() {
        Ok(out)
    } else {
        Err(diags)
    }
}

/// Deepest table nesting [`collect_leaves`] descends into; a deeper table
/// is reported as one (refused) value.
const MAX_LEAF_DEPTH: usize = 8;

/// Most values [`collect_leaves`] reports.
const MAX_LEAVES: usize = 1024;

/// The paths of `table`'s values: a managed key is a leaf whatever its
/// value; any other table is descended into, so `sessiond.listen.enabled`
/// is reported whole. Bounded in depth and count.
fn collect_leaves<'a>(
    prefix: &str,
    table: &'a toml::Table,
    depth: usize,
    out: &mut Vec<(String, &'a toml::Value)>,
) {
    for (k, v) in table {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        if out.len() >= MAX_LEAVES {
            return;
        }
        match v {
            toml::Value::Table(t)
                if !t.is_empty() && !is_managed(&path) && depth < MAX_LEAF_DEPTH =>
            {
                collect_leaves(&path, t, depth + 1, out);
            }
            _ => out.push((path, v)),
        }
    }
}

/// Paths in messages are clipped: a hostile document can have huge keys.
fn clip(s: &str) -> String {
    const MAX: usize = 80;
    if s.chars().count() <= MAX {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(MAX).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_only_paths() {
        for p in [
            "sessiond",
            "sessiond.listen.enabled",
            "sessiond.limits.panes",
            "relay.url",
            "services.sync",
            "services.tunnel",
            "sync.interval",
            "broker.enabled",
            "session.host",
            "session.host.prod1.read_only",
            "restore",
            "restore.after_crash",
            "restore.after_quit",
            "restore.placement",
            "restore.max_windows",
            "sharing",
            "sharing.accounts",
            "status_bar.command",
            "sessiond.status_command",
            "sessiond.status_command.weather",
            "plugin.io.zerkersec.agents.workspaces",
            "plugin.io.zerkersec.agents.launcher",
            "plugin.io.zerkersec.repositories.folders",
        ] {
            assert!(is_host_only(p), "{p}");
        }
        for p in [
            "session.lost_after",
            "sessions",
            "notify.accept_managed",
            "notify.rule",
            "font.size",
            "relays",
            "brokers.x",
            "synced",
            "restored",
            "restores.windows",
            "sharings",
            "sharing_accounts",
            // The bar itself travels; only its commands stay.
            "status_bar",
            "status_bar.show",
            "status_bar.left",
            "status_bar.format.time",
            "status_bar.commands",
            "overview.expand",
            "mouse.right_click",
            // A plugin's other settings travel.
            "plugin",
            "plugin.io.zerkersec.agents",
            "plugin.io.zerkersec.agents.keep_runs_days",
            "plugin.io.zerkersec.agents-ui.workspaces",
        ] {
            assert!(is_synced(p), "{p}");
        }
        // Every host-only table is a real section or key of the schema
        // (a plugin's keys are its manifest's).
        for t in HOST_ONLY.iter().filter(|t| !t.starts_with("plugin.")) {
            assert!(
                crate::SETTINGS
                    .iter()
                    .any(|s| s.path == *t || s.path.starts_with(&format!("{t}."))),
                "{t}"
            );
        }
    }

    #[test]
    fn managed_keys_are_notify_keys_of_the_schema() {
        for k in MANAGED_KEYS {
            assert!(k.starts_with("notify."), "{k}");
            assert!(crate::scope_of(k).is_some(), "{k}");
            assert!(is_synced(k), "{k}");
        }
        assert!(!is_managed("notify.accept_managed"));
    }

    #[test]
    fn managed_documents() {
        let ok = parse_managed(
            "[notify]\nlong_command = \"30s\"\n[[notify.rule]]\nname = \"a\"\nevents = [\"command.*\"]\n",
        )
        .unwrap();
        assert_eq!(ok["notify"]["long_command"].as_str(), Some("30s"));
        assert_eq!(ok["notify"]["rule"].as_array().map(Vec::len), Some(1));
        assert!(parse_managed("").unwrap().is_empty());
        for (doc, needle) in [
            (
                "[notify]\naccept_managed = false\n",
                "notify.accept_managed",
            ),
            (
                "[sessiond.listen]\nenabled = true\n",
                "sessiond.listen.enabled",
            ),
            ("font.size = 12\n", "font.size"),
            ("[notify]\nnope = 1\n", "notify.nope"),
            ("[services]\nsync = \"https://x\"\n", "services.sync"),
            ("[notify]\nlong_command = \"99h\"\n", "notify.long_command"),
            ("[notify]\nlong_command = 5\n", "notify.long_command"),
            ("[[notify.rule]]\nx = 1\n[[notify.rule]]\n= ", "TOML"),
        ] {
            let e = parse_managed(doc).expect_err(doc);
            assert!(
                e.iter().all(|d| d.severity == Severity::Error),
                "{doc}: {e:?}"
            );
            assert!(e.iter().any(|d| d.message.contains(needle)), "{doc}: {e:?}");
        }
    }
}
