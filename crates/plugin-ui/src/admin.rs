//! Where the plugins page reads grants and logs, and how it revokes
//! (spec 7.2). The shells hold one [`PluginAdmin`]; the page never reads
//! files itself.
//!
//! [`GrantsFile`] works on `<state>/plugins/grants.toml` in the format of
//! `crabitty_plugin_package::grants::Grants`. Opened on the store
//! ([`GrantsFile::platform`]), a revoke goes through the installer (its
//! lock, and the generation file bumped for other processes); the shell
//! then calls `PluginBridge::grants_changed`, and the host restarts the
//! plugin with the smaller set (spec 7.2). Logs are the host's (spec 4.7
//! keeps the last 1000 lines in memory): [`WithLogs`] puts the bridge's
//! `log_tail` in front of an admin.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crabitty_plugin_api::{Capability, PluginId};
use crabitty_plugin_package::grants::{Grant, Grants};

/// The largest grants file read (a state file of ours; bounded anyway).
const MAX_GRANTS_FILE: u64 = 1 << 20;

/// What the plugins page needs besides the bridge's summaries.
pub trait PluginAdmin: std::fmt::Debug {
    /// The grants of `plugin`, in the order given.
    fn grants(&self, plugin: &str) -> Vec<Grant>;

    /// Revokes one grant; `Ok(true)` when it was granted.
    fn revoke(&mut self, plugin: &str, cap: &Capability) -> Result<bool, String>;

    /// The last `lines` lines of the plugin's log, oldest first.
    fn log_tail(&self, plugin: &str, lines: usize) -> Vec<String> {
        let _ = (plugin, lines);
        Vec::new()
    }

    /// Problems the host found besides the plugin's state (a skipped key
    /// binding, a missing dependency).
    fn problems(&self, plugin: &str) -> Vec<String> {
        let _ = plugin;
        Vec::new()
    }

    /// The plugin's install folder ("Open plugin folder").
    fn folder(&self, plugin: &str) -> Option<PathBuf> {
        let _ = plugin;
        None
    }
}

/// Grants in `grants.toml`.
#[derive(Clone, Debug)]
pub struct GrantsFile {
    path: PathBuf,
    /// The store, when opened on it: revokes go through its installer.
    layout: Option<crabitty_plugin_package::store::Layout>,
}

impl GrantsFile {
    /// The file at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self { path, layout: None }
    }

    /// The store's grants file (`Layout::platform`), revoking through the
    /// installer; `None` without a home directory.
    pub fn platform() -> Option<Self> {
        let layout = crabitty_plugin_package::store::Layout::platform()?;
        Some(Self {
            path: layout.grants_file(),
            layout: Some(layout),
        })
    }

    /// The grants file of the plugin store (`Layout::grants_file` of
    /// `Layout::platform`, the resolver the installer and the host use;
    /// plugins spec 7.6).
    pub fn default_path() -> Option<PathBuf> {
        crabitty_plugin_package::store::Layout::platform().map(|l| l.grants_file())
    }

    /// The path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the file; a missing or unreadable file is no grants.
    pub fn load(&self) -> Grants {
        let Ok(f) = std::fs::File::open(&self.path) else {
            return Grants::default();
        };
        let mut text = String::new();
        if f.take(MAX_GRANTS_FILE).read_to_string(&mut text).is_err() {
            return Grants::default();
        }
        toml::from_str(&text).unwrap_or_default()
    }

    /// Writes the file: a sibling temporary file renamed over it.
    pub fn save(&self, grants: &Grants) -> Result<(), String> {
        let text = toml::to_string(grants).map_err(|e| e.to_string())?;
        let dir = self
            .path
            .parent()
            .ok_or_else(|| "the grants file has no folder".to_owned())?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(".grants-{}.tmp", std::process::id()));
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })
    }
}

impl PluginAdmin for GrantsFile {
    fn grants(&self, plugin: &str) -> Vec<Grant> {
        let Ok(id) = PluginId::parse(plugin) else {
            return Vec::new();
        };
        self.load().plugin.remove(&id).unwrap_or_default()
    }

    fn revoke(&mut self, plugin: &str, cap: &Capability) -> Result<bool, String> {
        let id = PluginId::parse(plugin).map_err(|e| e.to_string())?;
        if let Some(layout) = &self.layout {
            let mut inst = crabitty_plugin_package::installer::FsInstaller::open(layout.clone())
                .map_err(|e| e.to_string())?;
            return inst.revoke(&id, cap).map_err(|e| e.to_string());
        }
        let mut g = self.load();
        let was = g.revoke(&id, cap);
        if was {
            self.save(&g)?;
        }
        Ok(was)
    }
}

/// An admin with the plugin logs from somewhere else (the bridge's
/// `log_tail`); everything else is the inner admin's.
pub struct WithLogs<'a> {
    /// The admin.
    pub inner: &'a dyn PluginAdmin,
    /// All lines of a plugin's log, oldest first.
    pub logs: &'a dyn Fn(&str) -> Vec<String>,
}

impl std::fmt::Debug for WithLogs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WithLogs")
            .field("inner", &self.inner)
            .finish()
    }
}

impl PluginAdmin for WithLogs<'_> {
    fn grants(&self, plugin: &str) -> Vec<Grant> {
        self.inner.grants(plugin)
    }
    fn revoke(&mut self, _: &str, _: &Capability) -> Result<bool, String> {
        Err("read-only view".into())
    }
    fn log_tail(&self, plugin: &str, lines: usize) -> Vec<String> {
        let all = (self.logs)(plugin);
        all[all.len().saturating_sub(lines)..].to_vec()
    }
    fn problems(&self, plugin: &str) -> Vec<String> {
        self.inner.problems(plugin)
    }
    fn folder(&self, plugin: &str) -> Option<PathBuf> {
        self.inner.folder(plugin)
    }
}

/// An in-memory admin (tests, and a process without a state directory).
#[derive(Clone, Debug, Default)]
pub struct MemoryAdmin {
    /// Grants.
    pub grants: Grants,
    /// Log lines per plugin.
    pub logs: BTreeMap<String, Vec<String>>,
    /// Problems per plugin.
    pub problems: BTreeMap<String, Vec<String>>,
}

impl PluginAdmin for MemoryAdmin {
    fn grants(&self, plugin: &str) -> Vec<Grant> {
        PluginId::parse(plugin)
            .ok()
            .and_then(|id| self.grants.plugin.get(&id).cloned())
            .unwrap_or_default()
    }

    fn revoke(&mut self, plugin: &str, cap: &Capability) -> Result<bool, String> {
        let id = PluginId::parse(plugin).map_err(|e| e.to_string())?;
        Ok(self.grants.revoke(&id, cap))
    }

    fn log_tail(&self, plugin: &str, lines: usize) -> Vec<String> {
        let all = self.logs.get(plugin).map_or(&[][..], Vec::as_slice);
        all[all.len().saturating_sub(lines)..].to_vec()
    }

    fn problems(&self, plugin: &str) -> Vec<String> {
        self.problems.get(plugin).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_plugin_package::grants::GrantHow;

    #[test]
    fn grants_file_round_trip_and_revoke() {
        let dir = std::env::temp_dir().join(format!("plugin-ui-grants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut f = GrantsFile::new(dir.join("plugins").join("grants.toml"));
        assert!(f.grants("dev.example.p").is_empty(), "missing file");
        let id = PluginId::parse("dev.example.p").unwrap();
        let mut g = Grants::default();
        for cap in [Capability::ScrollbackRead, Capability::UiStatus] {
            g.plugin.entry(id.clone()).or_default().push(Grant {
                capability: cap,
                how: GrantHow::Individual,
                at: 5,
            });
        }
        f.save(&g).unwrap();
        assert_eq!(f.grants("dev.example.p").len(), 2);
        assert_eq!(
            f.revoke("dev.example.p", &Capability::ScrollbackRead),
            Ok(true)
        );
        assert_eq!(
            f.revoke("dev.example.p", &Capability::ScrollbackRead),
            Ok(false)
        );
        let left = f.grants("dev.example.p");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].capability, Capability::UiStatus);
        assert!(f.grants("../escape").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_log_tail() {
        let mut m = MemoryAdmin::default();
        m.logs.insert(
            "dev.example.p".into(),
            (0..10).map(|i| i.to_string()).collect(),
        );
        assert_eq!(m.log_tail("dev.example.p", 3), ["7", "8", "9"]);
        assert!(m.log_tail("dev.example.q", 3).is_empty());
    }
}
