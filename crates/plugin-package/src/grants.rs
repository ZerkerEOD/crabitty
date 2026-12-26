//! Capability grants (spec 7.2): what the user allowed, stored per plugin
//! in the state directory (`grants.toml`), shown on the plugin's details
//! page and in `+plugin grants`, revocable at any time (a revoke
//! takes effect at once: the host deactivates the plugin and re-activates
//! it with the smaller set).
//!
//! **The "never" cells of the trust table** (spec 7.1) cannot be stored:
//! [`Grants::grant`] refuses a capability whose mode for the plugin's
//! trust and tier is [`GrantMode::Never`] (or [`GrantMode::FirstUse`],
//! which is asked each session and never stored) or that the manifest does
//! not declare, and [`Grants::sanitize`], run on every load, drops any such
//! entry a hand-edited or stale file contains, so the host never sees one.
//!
//! **Use log** (spec 7.2): [`CapabilityLog`] appends JSON lines (plugin,
//! capability, target, time; never content) to
//! `<state>/plugins/capability-log.jsonl`, rotated to `.1` at
//! [`MAX_LOG_BYTES`] (so at most twice that on disk). A use is written at
//! once, unless the same one (plugin, capability, target, allowed or
//! refused) has a line less than [`REPEAT_SECS`] old: then it is counted,
//! and a later line carries the count ([`CapabilityUse::more`]), so that a
//! plugin that asks every few seconds does not push what the others did
//! out of the file. The first use of each capability is also kept in
//! `grants.toml` for display.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crabitty_plugin_api::{Capability, GrantMode, PluginId, PluginKind, TrustLevel};
use serde::{Deserialize, Serialize};

/// The log file is rotated when it reaches this size.
pub const MAX_LOG_BYTES: u64 = 10 << 20;
/// Longest target recorded in the log.
pub const MAX_TARGET: usize = 256;
/// The same use again within this many seconds of its last line is counted
/// and not written.
pub const REPEAT_SECS: u64 = 60;
/// Most uses whose last line is remembered. Beyond it the one not used for
/// the longest time is forgotten (its count is written first), which only
/// means that its next use is written at once.
pub const MAX_RECENT: usize = 1024;

/// One granted capability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// The capability string.
    pub capability: Capability,
    /// How it was granted.
    pub how: GrantHow,
    /// When, seconds since the Unix epoch.
    pub at: u64,
}

/// How a grant came about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantHow {
    /// Bundled or low-risk declaration.
    Declared,
    /// The install consent.
    Install,
    /// Its own confirmation at install.
    Individual,
    /// A first-use prompt (session grants are never stored).
    FirstUse,
}

impl GrantHow {
    /// The stored form of a grant mode (`None` for modes never stored).
    pub fn of(mode: GrantMode) -> Option<Self> {
        match mode {
            GrantMode::Declared => Some(Self::Declared),
            GrantMode::Install => Some(Self::Install),
            GrantMode::Individual => Some(Self::Individual),
            GrantMode::FirstUse | GrantMode::Never => None,
        }
    }
}

/// What a grant is checked against: the installed plugin's trust, tier and
/// declared capabilities.
#[derive(Clone, Copy, Debug)]
pub struct GrantContext<'a> {
    /// Trust level of the installed plugin.
    pub trust: TrustLevel,
    /// Tier.
    pub kind: PluginKind,
    /// The manifest's capabilities.
    pub declared: &'a [Capability],
}

impl GrantContext<'_> {
    /// The stored form of granting `cap`, or why it cannot be stored.
    pub fn check(&self, cap: &Capability) -> Result<GrantHow, GrantError> {
        if !self.declared.contains(cap) {
            return Err(GrantError::NotDeclared(cap.to_string()));
        }
        match cap.grant(self.trust, self.kind) {
            GrantMode::Never => Err(GrantError::Never(cap.to_string())),
            GrantMode::FirstUse => Err(GrantError::FirstUseOnly(cap.to_string())),
            m => GrantHow::of(m).ok_or_else(|| GrantError::Never(cap.to_string())),
        }
    }
}

/// Why a grant was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantError {
    /// The manifest does not list it.
    NotDeclared(String),
    /// The trust table says "never" for this plugin.
    Never(String),
    /// Asked at first use each session; never stored.
    FirstUseOnly(String),
}

impl std::fmt::Display for GrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotDeclared(c) => write!(f, "{c} is not declared in the plugin's manifest"),
            Self::Never(c) => write!(f, "{c} can never be granted to this plugin"),
            Self::FirstUseOnly(c) => write!(f, "{c} is asked for at first use, not granted ahead"),
        }
    }
}

impl std::error::Error for GrantError {}

/// Every plugin's grants.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grants {
    /// Per plugin id.
    #[serde(default)]
    pub plugin: BTreeMap<PluginId, Vec<Grant>>,
    /// First use of each capability (its name), per plugin, seconds since
    /// the epoch.
    #[serde(default)]
    pub used: BTreeMap<PluginId, BTreeMap<String, u64>>,
}

impl Grants {
    /// The granted capabilities of `id`.
    pub fn of(&self, id: &PluginId) -> Vec<Capability> {
        self.plugin
            .get(id)
            .map(|g| g.iter().map(|g| g.capability.clone()).collect())
            .unwrap_or_default()
    }

    /// Records a grant (replacing an equal capability's), after checking it
    /// against `ctx`; `how` comes from the trust table, never the caller.
    pub fn grant(
        &mut self,
        id: &PluginId,
        capability: Capability,
        at: u64,
        ctx: GrantContext<'_>,
    ) -> Result<(), GrantError> {
        let how = ctx.check(&capability)?;
        let list = self.plugin.entry(id.clone()).or_default();
        list.retain(|g| g.capability != capability);
        list.push(Grant {
            capability,
            how,
            at,
        });
        Ok(())
    }

    /// Revokes one capability; `true` if it was granted.
    pub fn revoke(&mut self, id: &PluginId, cap: &Capability) -> bool {
        let Some(list) = self.plugin.get_mut(id) else {
            return false;
        };
        let before = list.len();
        list.retain(|g| &g.capability != cap);
        let changed = before != list.len();
        if list.is_empty() {
            self.plugin.remove(id);
        }
        changed
    }

    /// Forgets a plugin (uninstall).
    pub fn forget(&mut self, id: &PluginId) {
        self.plugin.remove(id);
        self.used.remove(id);
    }

    /// Drops every grant that `ctx` (per plugin; `None` = not installed)
    /// refuses: undeclared capabilities, "never" and first-use cells, and
    /// plugins that are gone. Returns how many were dropped. Run on every
    /// load, so a hand-edited file cannot grant what the table forbids.
    pub fn sanitize<'a>(&mut self, ctx: impl Fn(&PluginId) -> Option<GrantContext<'a>>) -> usize {
        let mut dropped = 0;
        self.plugin.retain(|id, list| {
            let Some(c) = ctx(id) else {
                dropped += list.len();
                return false;
            };
            let before = list.len();
            list.retain(|g| c.check(&g.capability).is_ok());
            // The mode is recomputed: a stored `how` never widens a grant.
            for g in list.iter_mut() {
                if let Ok(how) = c.check(&g.capability) {
                    g.how = how;
                }
            }
            dropped += before - list.len();
            !list.is_empty()
        });
        self.used.retain(|id, _| ctx(id).is_some());
        dropped
    }

    /// [`sanitize`](Self::sanitize) for one plugin only (an update checks
    /// its kept grants against the new version).
    pub fn sanitize_one(&mut self, id: &PluginId, ctx: GrantContext<'_>) -> usize {
        let Some(list) = self.plugin.get_mut(id) else {
            return 0;
        };
        let before = list.len();
        list.retain(|g| ctx.check(&g.capability).is_ok());
        for g in list.iter_mut() {
            if let Ok(how) = ctx.check(&g.capability) {
                g.how = how;
            }
        }
        let dropped = before - list.len();
        if list.is_empty() {
            self.plugin.remove(id);
        }
        dropped
    }

    /// Parses `grants.toml` (callers cap the read).
    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// Serialises.
    pub fn to_toml(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }
}

/// One use of a capability, as the host reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityUse {
    /// Seconds since the Unix epoch.
    pub t: u64,
    /// Plugin id.
    pub plugin: String,
    /// Capability name (`scrollback.read`, `net`, …).
    pub cap: String,
    /// What it was used on: a pane id, host, path or program. Never
    /// content. Clipped to [`MAX_TARGET`] bytes, control characters
    /// removed.
    pub target: String,
    /// The attempt was refused (a brokered operation outside the grants).
    /// Absent in the file for a use.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub denied: bool,
    /// How many more times the same use (plugin, capability, target,
    /// `denied`) was made by the same process since its previous line,
    /// without a line of their own. Absent in the file for none, and in
    /// every line of an older version.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: u64,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's signature
fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl CapabilityUse {
    /// How many uses the line stands for: itself and those counted in it.
    pub fn times(&self) -> u64 {
        self.more.saturating_add(1)
    }
}

/// What the host calls for grants and the use log (spec 7.2). Implemented
/// by [`FileLedger`]; the host may wrap it.
pub trait CapabilityLedger: Send + Sync {
    /// The stored grants of `id` (already checked against the trust
    /// table).
    fn granted(&self, id: &PluginId) -> Vec<Capability>;
    /// Records one use: appended to the log, and the first use of each
    /// capability remembered.
    fn record_use(&self, plugin: &PluginId, capability: &Capability, target: &str);
}

/// The bounded, rotating JSON Lines log: `<state>/plugins/capability-log.jsonl`,
/// the one file every writer uses (the host's calls, event deliveries and
/// the service broker), rotated to `.1`.
#[derive(Debug)]
pub struct CapabilityLog {
    path: PathBuf,
    max: u64,
    /// What was written lately; also serialises appends and rotation
    /// within the process. Another process that writes the same file
    /// counts its own uses.
    recent: Mutex<Recent>,
}

/// Plugin, capability, target, refused.
type UseKey = (String, String, String, bool);

/// The uses with a recent line.
#[derive(Debug, Default)]
struct Recent {
    uses: HashMap<UseKey, Written>,
    /// When counts that wait were last looked for.
    swept: u64,
}

/// The last line of one use, and what came after it.
#[derive(Clone, Copy, Debug)]
struct Written {
    /// The time in its last line.
    line: u64,
    /// The time of its last use.
    last: u64,
    /// Uses since that line.
    waiting: u64,
}

/// Whether `t` is less than [`REPEAT_SECS`] after `since` (not when the
/// clock was set back).
fn soon_after(t: u64, since: u64) -> bool {
    t.checked_sub(since).is_some_and(|d| d < REPEAT_SECS)
}

/// The line for uses that wait: the last of them, with the others counted.
fn waiting_line(key: &UseKey, w: Written) -> Option<CapabilityUse> {
    let more = w.waiting.checked_sub(1)?;
    let (plugin, cap, target, denied) = key.clone();
    Some(CapabilityUse {
        t: w.last,
        plugin,
        cap,
        target,
        denied,
        more,
    })
}

impl CapabilityLog {
    /// A log at `path`, rotated at `max` bytes.
    pub fn new(path: impl Into<PathBuf>, max: u64) -> Self {
        Self {
            path: path.into(),
            max,
            recent: Mutex::new(Recent::default()),
        }
    }

    /// The rotated file.
    pub fn rotated(&self) -> PathBuf {
        let mut p = self.path.clone().into_os_string();
        p.push(".1");
        PathBuf::from(p)
    }

    /// Records one use: a line at once, or a count when the same use has a
    /// line less than [`REPEAT_SECS`] old. A use that could not be written
    /// is counted too when an earlier one was.
    pub fn append(&self, u: &CapabilityUse) -> std::io::Result<()> {
        let mut u = u.clone();
        u.target = clean_target(&u.target);
        let key = (u.plugin.clone(), u.cap.clone(), u.target.clone(), u.denied);
        let mut r = self.recent();
        if let Some(w) = r.uses.get_mut(&key) {
            if soon_after(u.t, w.line) {
                w.last = u.t;
                w.waiting = w.waiting.saturating_add(u.times());
                return Ok(());
            }
            let times = u.times();
            u.more = u.more.saturating_add(w.waiting);
            if let Err(e) = self.write(&u) {
                w.last = u.t;
                w.waiting = w.waiting.saturating_add(times);
                return Err(e);
            }
        } else {
            self.write(&u)?;
        }
        r.uses.insert(
            key.clone(),
            Written {
                line: u.t,
                last: u.t,
                waiting: 0,
            },
        );
        self.tidy(&mut r, &key, u.t);
        Ok(())
    }

    /// Writes every count that waits, for a process that ends. (One that is
    /// killed loses the counts of its last minute or two, never the lines
    /// that say a plugin made that use.)
    pub fn flush(&self) {
        let mut r = self.recent();
        self.write_waiting(&mut r, |_, _| true);
    }

    fn recent(&self) -> std::sync::MutexGuard<'_, Recent> {
        self.recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// After a line for `key` at `t`: once every [`REPEAT_SECS`], counts of
    /// other uses that waited that long are written and uses that stopped
    /// are forgotten; and the table is kept to [`MAX_RECENT`].
    fn tidy(&self, r: &mut Recent, key: &UseKey, t: u64) {
        if !soon_after(t, r.swept) {
            r.swept = t;
            self.write_waiting(r, |k, w| k != key && !soon_after(t, w.line));
            r.uses
                .retain(|k, w| k == key || w.waiting > 0 || soon_after(t, w.line));
        }
        while r.uses.len() > MAX_RECENT {
            let oldest = r
                .uses
                .iter()
                .filter(|(k, _)| *k != key)
                .min_by_key(|(_, w)| w.last)
                .map(|(k, _)| k.clone());
            let Some(oldest) = oldest else { return };
            if let Some(line) = r
                .uses
                .remove(&oldest)
                .and_then(|w| waiting_line(&oldest, w))
            {
                let _ = self.write(&line);
            }
        }
    }

    /// Writes the counts that wait of the uses `which` names, oldest first.
    /// One that cannot be written goes on waiting.
    fn write_waiting(&self, r: &mut Recent, which: impl Fn(&UseKey, &Written) -> bool) {
        let mut lines: Vec<(&mut Written, CapabilityUse)> = r
            .uses
            .iter_mut()
            .filter(|(k, w)| which(k, w))
            .filter_map(|(k, w)| waiting_line(k, *w).map(|line| (w, line)))
            .collect();
        lines.sort_by_key(|(_, line)| line.t);
        for (w, line) in lines {
            if self.write(&line).is_ok() {
                w.line = line.t;
                w.waiting = 0;
            }
        }
    }

    /// Appends one line (rotating first when the file is full). The caller
    /// holds the lock.
    fn write(&self, u: &CapabilityUse) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(u).map_err(std::io::Error::other)?;
        line.push(b'\n');
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let len = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if len + line.len() as u64 > self.max {
            std::fs::rename(&self.path, self.rotated()).or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            })?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(&line)
    }

    /// Every line of the rotated and the current file, oldest first;
    /// unparsable lines are skipped.
    pub fn read_all(&self) -> Vec<CapabilityUse> {
        let mut out = Vec::new();
        for p in [self.rotated(), self.path.clone()] {
            if let Ok(text) = std::fs::read_to_string(&p) {
                out.extend(text.lines().filter_map(|l| serde_json::from_str(l).ok()));
            }
        }
        out
    }
}

/// Clips a target and removes control and bidirectional-formatting
/// characters.
fn clean_target(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_control()
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_TARGET {
            break;
        }
        out.push(c);
    }
    out
}

/// The grants file and the log, as the host uses them.
#[derive(Debug)]
pub struct FileLedger {
    grants_path: PathBuf,
    state: Mutex<Grants>,
    log: CapabilityLog,
    now: fn() -> u64,
}

impl FileLedger {
    /// Opens the ledger: `grants` (already sanitised by the loader, see
    /// [`crate::installer::FsInstaller::load_grants`]) is persisted to
    /// `grants_path` when a first use is recorded.
    pub fn new(grants_path: PathBuf, grants: Grants, log: CapabilityLog) -> Self {
        Self {
            grants_path,
            state: Mutex::new(grants),
            log,
            now: crate::now,
        }
    }

    /// The log.
    pub fn log(&self) -> &CapabilityLog {
        &self.log
    }

    fn persist_first_use(&self, plugin: &PluginId, cap: &str, t: u64) -> std::io::Result<()> {
        let dir = self.grants_path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(".lock"))?;
        lock.lock()?;
        let mut on_disk = read_grants(&self.grants_path).map_err(std::io::Error::other)?;
        let added = on_disk
            .used
            .entry(plugin.clone())
            .or_default()
            .insert_if_absent(cap, t);
        let r = if added {
            crate::fsutil::write_atomic(&self.grants_path, on_disk.to_toml().as_bytes())
        } else {
            Ok(())
        };
        let _ = lock.unlock();
        r
    }
}

impl CapabilityLedger for FileLedger {
    fn granted(&self, id: &PluginId) -> Vec<Capability> {
        self.state.lock().map(|g| g.of(id)).unwrap_or_default()
    }

    fn record_use(&self, plugin: &PluginId, capability: &Capability, target: &str) {
        self.record_name(plugin, capability.name(), target);
    }
}

impl FileLedger {
    /// [`CapabilityLedger::record_use`] by capability name (`net`,
    /// `fs.read`, ...), as the host's calls and the broker report it.
    pub fn record_name(&self, plugin: &PluginId, capability: &str, target: &str) {
        let t = (self.now)();
        let _ = self.log.append(&CapabilityUse {
            t,
            plugin: plugin.to_string(),
            cap: capability.to_owned(),
            target: target.to_owned(),
            denied: false,
            more: 0,
        });
        let Ok(mut g) = self.state.lock() else {
            return;
        };
        let first = g
            .used
            .entry(plugin.clone())
            .or_default()
            .insert_if_absent(capability, t);
        if first {
            // Merge into the file as it is now, under the installer's
            // lock: the tool may have revoked a grant since this ledger was
            // loaded, and writing the stale snapshot would undo that.
            let _ = self.persist_first_use(plugin, capability, t);
        }
    }

    /// A refused attempt (a brokered operation outside the grants): logged
    /// with `denied`, never a first use.
    pub fn record_denied(&self, plugin: &PluginId, capability: &str, target: &str) {
        let _ = self.log.append(&CapabilityUse {
            t: (self.now)(),
            plugin: plugin.to_string(),
            cap: capability.to_owned(),
            target: target.to_owned(),
            denied: true,
            more: 0,
        });
    }
}

trait InsertIfAbsent {
    fn insert_if_absent(&mut self, k: &str, v: u64) -> bool;
}

impl InsertIfAbsent for BTreeMap<String, u64> {
    fn insert_if_absent(&mut self, k: &str, v: u64) -> bool {
        if self.contains_key(k) {
            false
        } else {
            self.insert(k.to_owned(), v);
            true
        }
    }
}

/// Reads a grants file; missing means empty.
pub fn read_grants(path: &Path) -> Result<Grants, String> {
    match crate::fsutil::read_capped(path, 4 << 20) {
        Ok(None) => Ok(Grants::default()),
        Ok(Some(b)) => {
            let s = String::from_utf8(b).map_err(|_| "grants file is not UTF-8".to_owned())?;
            Grants::parse(&s)
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_revoke_round_trip() {
        let id = PluginId::parse("dev.example.x").unwrap();
        let declared = [
            Capability::ScrollbackRead,
            Capability::PtyWrite { any: true },
        ];
        let ctx = GrantContext {
            trust: TrustLevel::Signed,
            kind: PluginKind::Component,
            declared: &declared,
        };
        let mut g = Grants::default();
        g.grant(&id, Capability::ScrollbackRead, 1, ctx).unwrap();
        assert_eq!(g.plugin[&id][0].how, GrantHow::Individual);
        // Never cell, undeclared, first use.
        assert!(matches!(
            g.grant(&id, Capability::PtyWrite { any: true }, 1, ctx),
            Err(GrantError::Never(_))
        ));
        assert!(matches!(
            g.grant(&id, Capability::Secrets, 1, ctx),
            Err(GrantError::NotDeclared(_))
        ));
        let text = g.to_toml();
        let back = Grants::parse(&text).unwrap();
        assert_eq!(back, g);
        assert!(g.revoke(&id, &Capability::ScrollbackRead));
        assert!(g.of(&id).is_empty());
    }

    #[test]
    fn sanitize_drops_never_cells_from_a_hand_edited_file() {
        let text = r#"
[[plugin."dev.example.x"]]
capability = "pty.write:any"
how = "declared"
at = 1

[[plugin."dev.example.x"]]
capability = "ui.notify"
how = "declared"
at = 1

[[plugin."dev.example.gone"]]
capability = "ui.notify"
how = "install"
at = 1
"#;
        let mut g = Grants::parse(text).unwrap();
        let x = PluginId::parse("dev.example.x").unwrap();
        let declared = [Capability::PtyWrite { any: true }, Capability::UiNotify];
        let n = g.sanitize(|id| {
            (id == &x).then_some(GrantContext {
                trust: TrustLevel::Unsigned,
                kind: PluginKind::Component,
                declared: &declared,
            })
        });
        assert_eq!(n, 2);
        assert_eq!(g.of(&x), vec![Capability::UiNotify]);
        // "declared" is recomputed to what the table says.
        assert_eq!(g.plugin[&x][0].how, GrantHow::Install);
    }

    #[test]
    fn log_rotates_and_cleans() {
        let dir = std::env::temp_dir().join(format!("hpkg-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = CapabilityLog::new(dir.join("capability-log.jsonl"), 300);
        for i in 0..20 {
            log.append(&CapabilityUse {
                t: i,
                plugin: "dev.example.x".into(),
                cap: "net".into(),
                target: format!("host\u{1b}[31m\u{202e}{i}"),
                denied: false,
                more: 0,
            })
            .unwrap();
        }
        let cur = std::fs::metadata(dir.join("capability-log.jsonl"))
            .unwrap()
            .len();
        assert!(cur <= 300);
        assert!(log.rotated().exists());
        let all = log.read_all();
        assert!(!all.is_empty() && all.len() < 20);
        assert!(
            all.iter()
                .all(|u| !u.target.contains('\u{1b}') && !u.target.contains('\u{202e}'))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A log in a folder of its own, and that folder.
    fn log_in(tag: &str, max: u64) -> (CapabilityLog, PathBuf) {
        let dir = std::env::temp_dir().join(format!("hpkg-log-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (
            CapabilityLog::new(dir.join("capability-log.jsonl"), max),
            dir,
        )
    }

    fn a_use(t: u64, target: &str) -> CapabilityUse {
        CapabilityUse {
            t,
            plugin: "dev.example.x".into(),
            cap: "fs.read".into(),
            target: target.into(),
            denied: false,
            more: 0,
        }
    }

    /// Time and count of each line.
    fn lines(log: &CapabilityLog) -> Vec<(u64, u64)> {
        log.read_all().iter().map(|u| (u.t, u.more)).collect()
    }

    /// Broken, a plugin that asks every few seconds would fill the file and
    /// push out what the others did, or uses would vanish uncounted.
    #[test]
    fn the_same_use_again_is_counted_and_not_written() {
        let (log, dir) = log_in("repeat", MAX_LOG_BYTES);
        for i in 0..100 {
            log.append(&a_use(1_000 + i / 2, "/a")).unwrap();
            // The first is there at once, for whoever looks right away.
            assert_eq!(lines(&log), [(1_000, 0)]);
        }
        let text = std::fs::read_to_string(dir.join("capability-log.jsonl")).unwrap();
        assert!(!text.contains("more"), "absent for none: {text}");
        // One second short of the minute, then the minute.
        log.append(&a_use(1_059, "/a")).unwrap();
        assert_eq!(lines(&log).len(), 1);
        log.append(&a_use(1_060, "/a")).unwrap();
        assert_eq!(lines(&log), [(1_000, 0), (1_060, 100)]);
        assert_eq!(
            log.read_all().iter().map(CapabilityUse::times).sum::<u64>(),
            102
        );
        // Counted anew from there; a clock set back writes at once.
        log.append(&a_use(1_061, "/a")).unwrap();
        assert_eq!(lines(&log).len(), 2);
        log.append(&a_use(500, "/a")).unwrap();
        assert_eq!(lines(&log)[2], (500, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken, something new a plugin did would be hidden among repeats of
    /// something else: a refusal behind a use, another file, another plugin.
    #[test]
    fn another_use_has_a_line_of_its_own_at_once() {
        let (log, dir) = log_in("other", MAX_LOG_BYTES);
        let base = a_use(10, "/a");
        let all = [
            base.clone(),
            CapabilityUse {
                target: "/b".into(),
                ..base.clone()
            },
            CapabilityUse {
                cap: "fs.write".into(),
                ..base.clone()
            },
            CapabilityUse {
                plugin: "dev.example.y".into(),
                ..base.clone()
            },
            CapabilityUse {
                denied: true,
                ..base
            },
        ];
        for _ in 0..3 {
            for u in &all {
                log.append(u).unwrap();
            }
        }
        assert_eq!(log.read_all(), all);
        // At the end each count is written, once.
        log.flush();
        log.flush();
        let got = log.read_all();
        assert_eq!(got.len(), 2 * all.len());
        assert!(got[all.len()..].iter().all(|u| u.more == 1), "{got:?}");
        assert_eq!(got.iter().map(CapabilityUse::times).sum::<u64>(), 15);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken, the count of a use that stopped would wait until the process
    /// ends, or its place in the table would never be given back.
    #[test]
    fn a_count_that_waited_a_minute_goes_out_with_the_next_line() {
        let (log, dir) = log_in("sweep", MAX_LOG_BYTES);
        for t in [100, 105, 110] {
            log.append(&a_use(t, "/a")).unwrap();
        }
        log.append(&a_use(161, "/b")).unwrap();
        // The last repeat, and the one before it counted.
        assert_eq!(lines(&log), [(100, 0), (161, 0), (110, 1)]);
        log.append(&a_use(300, "/c")).unwrap();
        assert_eq!(lines(&log).len(), 4);
        assert_eq!(log.recent().uses.len(), 1, "the others stopped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken, a plugin that touches ever new files would grow the host's
    /// memory, or a use pushed out of the table would lose its count.
    #[test]
    fn the_table_is_bounded_and_loses_no_count() {
        let (log, dir) = log_in("bound", MAX_LOG_BYTES);
        log.append(&a_use(1_000, "/first")).unwrap();
        log.append(&a_use(1_000, "/first")).unwrap();
        for i in 0..MAX_RECENT {
            log.append(&a_use(1_001, &format!("/{i}"))).unwrap();
        }
        assert_eq!(log.recent().uses.len(), MAX_RECENT);
        let of_first = || {
            log.read_all()
                .into_iter()
                .filter(|u| u.target == "/first")
                .map(|u| u.times())
                .collect::<Vec<_>>()
        };
        assert_eq!(of_first(), [1, 1], "written when it was forgotten");
        log.append(&a_use(1_002, "/first")).unwrap();
        assert_eq!(of_first(), [1, 1, 1], "at once: a line more, no less");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken, lines with a count would not count towards the size, or a
    /// rotated file would not be read with its counts.
    #[test]
    fn lines_with_a_count_rotate_like_the_others() {
        let (log, dir) = log_in("rotate", 400);
        for minute in 0..20u64 {
            for s in [0, 5, 10] {
                log.append(&a_use(1_000 + minute * 60 + s, "/a")).unwrap();
            }
        }
        let size = |p: PathBuf| std::fs::metadata(p).unwrap().len();
        assert!(size(dir.join("capability-log.jsonl")) <= 400);
        assert!(size(log.rotated()) <= 400);
        let got = lines(&log);
        assert_eq!(got.last(), Some(&(2_140, 2)));
        assert!(got.iter().all(|(_, more)| *more == 2), "{got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken, a log written before counts existed would read as empty, or
    /// a line with a count would not be read.
    #[test]
    fn an_older_file_is_read() {
        let (log, dir) = log_in("older", MAX_LOG_BYTES);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("capability-log.jsonl"),
            "{\"t\":1,\"plugin\":\"dev.example.x\",\"cap\":\"net\",\"target\":\"h\"}\n\
             {\"t\":2,\"plugin\":\"dev.example.x\",\"cap\":\"net\",\"target\":\"h\",\"denied\":true}\n\
             {\"t\":3,\"plugin\":\"dev.example.x\",\"cap\":\"net\",\"target\":\"h\",\"more\":7}\n",
        )
        .unwrap();
        let got = log.read_all();
        let times: Vec<(u64, bool, u64)> = got.iter().map(|u| (u.t, u.denied, u.times())).collect();
        assert_eq!(times, [(1, false, 1), (2, true, 1), (3, false, 8)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
