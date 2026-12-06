//! Managed notification rules (supporter-services spec 12):
//! `managed-notify.toml`, validated whole, evaluated after the host's own
//! rules. It implements `crate::msg::ManagedPort`.
//!
//! Owner: WP-SYNCD (wave 3).
//!
//! - **Apply** (`ManagedApply`, admin; the actor checks): the document is
//!   at most 1 MiB − 3 bytes, parsed with
//!   `crabitty_config::placement::parse_managed` (only `[notify]`'s rule,
//!   trigger and channel arrays and its scalar keys; never
//!   `accept_managed`), then checked with `RuleSet::load`; any invalid
//!   entry refuses the whole document. It is stored as
//!   `<state>/sessiond/managed-notify.toml` (0600, atomic). An empty
//!   document removes it. The answer names the channel secrets this host
//!   is missing (at most 64 names of at most 64 bytes, 6.4); a secret
//!   never travels in the document (the notify crate refuses a value
//!   where a name belongs).
//! - **Refusal:** `notify.accept_managed = false` refuses every document
//!   except the empty one (removing is always allowed) and leaves any
//!   stored document out of the rules in force.
//! - **Precedence** ([`effective_notify`]): the host's own `[notify]`
//!   entries first, then the managed ones; a managed rule, channel or
//!   trigger whose name equals a host entry's is left out (the host's own
//!   configuration wins), and so is a managed channel named like a
//!   built-in one (`desktop`, `log`, `push`). **Scalars** (`long_command`,
//!   `default_rules`, `log_text`; spec 12's open owner question, answered
//!   with the spec's default): the host's own value wins whenever the
//!   host's configuration sets the key explicitly (in the system file, the
//!   user file, `local.toml` or a `-o` override, [`host_set_scalars`]); a
//!   managed document only fills a scalar the host left unset. Managed
//!   entries beyond the rule set's caps (256 rules, 64 channels, 32
//!   triggers in all) are left out, so a document can never make the
//!   host's own rules fail to load.
//! - **Audit:** every apply (stored or removed) is reported through
//!   [`ManagedOptions::audit`] with the document's SHA-256, for the access
//!   log's `managed_apply` record (the action itself is the integration
//!   owner's, `crate::msg::AccessAction`).
//! - A damaged or unsafe stored file is refused at start (never
//!   repaired): no managed rules apply until a new document replaces it.

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use crabitty_config::model::Notify;
use crabitty_crypto::KeyStore;
use crabitty_notify::{Diagnostic, RuleSet};

use crate::msg::ManagedPort;

/// The stored document's name inside `<state>/sessiond`.
pub const MANAGED_FILE: &str = "managed-notify.toml";
/// The largest document (6.4: 1 MiB − 3 bytes on the wire).
pub const MAX_DOC: usize = (1 << 20) - 3;
/// Most missing-secret names answered (6.4).
pub const MAX_MISSING: usize = 64;
/// Longest missing-secret name answered (6.4).
pub const MAX_MISSING_NAME: usize = 64;
/// The scalar keys a managed document may set.
pub const SCALARS: [&str; 3] = ["long_command", "default_rules", "log_text"];
/// Built-in channel names: host channels a managed one never replaces.
const BUILTIN_CHANNELS: [&str; 3] = crabitty_notify::BUILTIN_CHANNELS;

/// What an apply did, for the access log (`managed_apply`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedAudit {
    /// SHA-256 of the document as received.
    pub sha256: [u8; 32],
    /// The document was empty: the managed rules were removed.
    pub removed: bool,
}

/// Told the `[notify]` in force after a change.
pub type OnChange = Arc<dyn Fn(&Notify) + Send + Sync>;
/// Told each apply, for the access log.
pub type AuditFn = Arc<dyn Fn(&ManagedAudit) + Send + Sync>;

/// How the service is built.
pub struct ManagedOptions {
    /// `<state>/sessiond`.
    pub sessiond_dir: PathBuf,
    /// For the missing-secret check (`None`: every named secret is
    /// missing).
    pub key_store: Option<Arc<dyn KeyStore>>,
    /// The host's `[notify]` at start.
    pub host: Notify,
    /// The `[notify]` scalar paths the host's configuration sets
    /// ([`host_set_scalars`]).
    pub host_set: BTreeSet<String>,
    /// Called after the stored document changed, with the `[notify]` now
    /// in force ([`ManagedService::effective`]; the bus reloads it).
    pub on_change: Option<OnChange>,
    /// Called for every apply (the access log).
    pub audit: Option<AuditFn>,
}

struct Stored {
    table: toml::Table,
}

struct State {
    doc: Option<Stored>,
    refused: Option<String>,
    host: Notify,
    host_set: BTreeSet<String>,
}

/// The managed rules of this daemon.
pub struct ManagedService {
    o: ManagedOptions,
    state: Mutex<State>,
}

impl std::fmt::Debug for ManagedService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedService").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn diag(message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        item: None,
        message: message.into(),
    }
}

impl ManagedService {
    /// Loads the stored document, if any (a refused file is reported by
    /// [`ManagedService::refused`] and applies nothing).
    #[must_use]
    pub fn start(o: ManagedOptions) -> Arc<Self> {
        let path = o.sessiond_dir.join(MANAGED_FILE);
        let (doc, refused) = match load(&path) {
            Ok(d) => (d, None),
            Err(e) => (None, Some(e)),
        };
        let state = State {
            doc,
            refused,
            host: o.host.clone(),
            host_set: o.host_set.clone(),
        };
        Arc::new(Self {
            o,
            state: Mutex::new(state),
        })
    }

    /// Why the stored document was refused at start.
    #[must_use]
    pub fn refused(&self) -> Option<String> {
        lock(&self.state).refused.clone()
    }

    /// The host's configuration changed.
    pub fn set_host(&self, notify: &Notify, host_set: BTreeSet<String>) {
        let mut s = lock(&self.state);
        s.host = notify.clone();
        s.host_set = host_set;
    }

    /// The `[notify]` in force: the host's own, with the managed document
    /// after it ([`effective_notify`]).
    #[must_use]
    pub fn effective(&self) -> Notify {
        let s = lock(&self.state);
        effective_notify(&s.host, &s.host_set, s.doc.as_ref().map(|d| &d.table))
    }

    fn missing_secrets(&self, notify: &toml::Table) -> Vec<String> {
        let mut names = BTreeSet::new();
        if let Some(toml::Value::Array(chs)) = notify.get("channel") {
            for c in chs {
                if let Some(toml::Value::String(s)) = c.as_table().and_then(|t| t.get("secret")) {
                    names.insert(s.clone());
                }
            }
        }
        let service = crate::actor::channel_secret_service();
        names
            .into_iter()
            .filter(|n| n.len() <= MAX_MISSING_NAME)
            .filter(|n| {
                self.o
                    .key_store
                    .as_ref()
                    .is_none_or(|k| !matches!(k.get(&service, n), Ok(Some(_))))
            })
            .take(MAX_MISSING)
            .collect()
    }

    fn changed(&self, sha256: [u8; 32], removed: bool) {
        if let Some(a) = &self.o.audit {
            a(&ManagedAudit { sha256, removed });
        }
        if let Some(f) = &self.o.on_change {
            f(&self.effective());
        }
    }
}

impl ManagedPort for ManagedService {
    fn apply(&self, doc: &str) -> Result<Vec<String>, Vec<Diagnostic>> {
        if doc.len() > MAX_DOC {
            return Err(vec![diag(format!(
                "a managed document is at most {MAX_DOC} bytes"
            ))]);
        }
        let sha = crabitty_crypto::sha256(doc.as_bytes());
        let path = self.o.sessiond_dir.join(MANAGED_FILE);
        if doc.trim().is_empty() {
            remove(&path).map_err(|e| vec![diag(e)])?;
            {
                let mut s = lock(&self.state);
                s.doc = None;
                s.refused = None;
            }
            self.changed(sha, true);
            return Ok(Vec::new());
        }
        if !lock(&self.state).host.accept_managed {
            return Err(vec![diag(
                "this host does not accept managed rules (notify.accept_managed = false)",
            )]);
        }
        let table = check(doc)?;
        let notify = notify_of(&table);
        crate::persist::ensure_private_dir(&self.o.sessiond_dir)
            .map_err(|e| vec![diag(e.to_string())])?;
        crate::persist::write_atomic(&self.o.sessiond_dir, MANAGED_FILE, doc.as_bytes())
            .map_err(|e| vec![diag(e.to_string())])?;
        let missing = self.missing_secrets(&notify);
        {
            let mut s = lock(&self.state);
            s.doc = Some(Stored { table });
            s.refused = None;
        }
        self.changed(sha, false);
        Ok(missing)
    }

    fn current(&self) -> Option<toml::Table> {
        lock(&self.state).doc.as_ref().map(|d| d.table.clone())
    }
}

/// `[notify]` of a managed document's table (empty when absent).
fn notify_of(table: &toml::Table) -> toml::Table {
    table
        .get("notify")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default()
}

/// Checks a document as `apply` does: the placement rules, then the rule
/// set; any invalid entry refuses it whole.
pub fn check(doc: &str) -> Result<toml::Table, Vec<Diagnostic>> {
    let table = crabitty_config::placement::parse_managed(doc).map_err(|ds| {
        ds.into_iter()
            .take(64)
            .map(|d| {
                if d.line > 0 {
                    diag(format!(
                        "line {}, column {}: {}",
                        d.line, d.column, d.message
                    ))
                } else {
                    diag(d.message)
                }
            })
            .collect::<Vec<_>>()
    })?;
    let notify = notify_of(&table);
    let (rules, diags) = RuleSet::load(&notify);
    if rules.rejected() > 0 {
        return Err(if diags.is_empty() {
            vec![diag("the document holds invalid entries")]
        } else {
            diags
        });
    }
    Ok(table)
}

fn load(path: &std::path::Path) -> Result<Option<Stored>, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    let b = crate::persist::read_private(path, MAX_DOC).map_err(|e| e.to_string())?;
    let text =
        String::from_utf8(b).map_err(|_| format!("{}: not UTF-8 (refused)", path.display()))?;
    let table = check(&text).map_err(|ds| {
        format!(
            "{}: refused ({})",
            path.display(),
            ds.first().map_or("invalid", |d| d.message.as_str())
        )
    })?;
    Ok(Some(Stored { table }))
}

fn remove(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The `managed_doc` fuzz target's body (spec 23.4): any bytes as a
/// managed document through the checks of `apply`, then the merge with a
/// host that has entries of its own. Never panics.
#[doc(hidden)]
pub fn fuzz_managed_doc(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    if text.len() > MAX_DOC {
        return;
    }
    if let Ok(table) = check(&text) {
        let host = crabitty_config::parse_str(
            "[notify]\nlog_text = true\n[[notify.channel]]\nname = \"h\"\nkind = \"test\"\n[[notify.rule]]\nname = \"r\"\nevents = [\"bell\"]\nchannels = [\"h\"]\n",
            crabitty_config::Layer::User,
        )
        .map(|l| l.config.notify)
        .unwrap_or_default();
        let set: BTreeSet<String> = ["notify.log_text".to_owned()].into();
        let eff = effective_notify(&host, &set, Some(&table));
        let (rules, _) = RuleSet::load(&eff.rules_table());
        // The merge never makes the host's own rules fail to load.
        assert_eq!(
            rules.rejected(),
            0,
            "a managed document broke the host's rules"
        );
    }
}

/// An entry's `name`.
fn entry_name(t: &toml::Table) -> Option<&str> {
    t.get("name").and_then(toml::Value::as_str)
}

/// The `[notify]` in force on a host: `host`, then the entries of the
/// managed document `managed` (its whole table, as
/// [`ManagedPort::current`] returns it) that no host entry of the same
/// name shadows, within the rule set's caps; each managed scalar only
/// where `host_set` does not list it (`notify.<key>`). Nothing managed
/// when the host refuses managed rules.
#[must_use]
pub fn effective_notify(
    host: &Notify,
    host_set: &BTreeSet<String>,
    managed: Option<&toml::Table>,
) -> Notify {
    let mut out = host.clone();
    let Some(m) = managed.filter(|_| host.accept_managed) else {
        return out;
    };
    let m = notify_of(m);
    use crabitty_config::model::RawTables;
    let merge = |own: &RawTables, key: &str, cap: usize, builtin: &[&str]| -> RawTables {
        let mut names: BTreeSet<String> = own
            .entries()
            .iter()
            .filter_map(|t| entry_name(t).map(str::to_owned))
            .collect();
        names.extend(builtin.iter().map(|s| (*s).to_owned()));
        let mut all = own.entries().to_vec();
        if let Some(toml::Value::Array(arr)) = m.get(key) {
            for v in arr {
                if all.len() >= cap {
                    break;
                }
                let Some(t) = v.as_table() else {
                    continue;
                };
                let Some(n) = entry_name(t) else {
                    continue;
                };
                if names.insert(n.to_owned()) {
                    all.push(t.clone());
                }
            }
        }
        RawTables(all)
    };
    out.rule = merge(&host.rule, "rule", crabitty_config::remote::MAX_RULES, &[]);
    out.channel = merge(
        &host.channel,
        "channel",
        crabitty_config::remote::MAX_CHANNELS,
        &BUILTIN_CHANNELS,
    );
    out.trigger = merge(
        &host.trigger,
        "trigger",
        crabitty_config::remote::MAX_TRIGGERS,
        &[],
    );
    let unset = |k: &str| !host_set.contains(&format!("notify.{k}"));
    if unset("long_command")
        && let Some(s) = m.get("long_command").and_then(toml::Value::as_str)
        && let Ok(d) = crabitty_config::units::Duration::parse(s)
    {
        out.long_command = d;
    }
    if unset("default_rules")
        && let Some(b) = m.get("default_rules").and_then(toml::Value::as_bool)
    {
        out.default_rules = b;
    }
    if unset("log_text")
        && let Some(b) = m.get("log_text").and_then(toml::Value::as_bool)
    {
        out.log_text = b;
    }
    out
}

/// The `[notify]` scalar keys ([`SCALARS`], as `notify.<key>`) the host's
/// own configuration sets: in the system file, the user file, its
/// `local.toml`, or a `-o` override. Unreadable files count as setting
/// nothing (the loader reports them).
#[must_use]
pub fn host_set_scalars(sources: &crabitty_config::Sources) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let files = sources
        .system
        .iter()
        .chain(sources.user.iter())
        .cloned()
        .chain(sources.local_file());
    for f in files {
        let Ok(cf) = crabitty_config::edit::read_config_file(&f) else {
            continue;
        };
        let Some(t) = crabitty_config::edit::parse_table(&cf.text) else {
            continue;
        };
        for k in SCALARS {
            let p = format!("notify.{k}");
            if crabitty_config::edit::lookup(&t, &p).is_some() {
                out.insert(p);
            }
        }
    }
    for o in &sources.overrides {
        let Some((key, _)) = o.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if let Some(k) = SCALARS.iter().find(|k| key == format!("notify.{k}")) {
            out.insert(format!("notify.{k}"));
        }
    }
    out
}
