//! Capability grants (spec 7.2): what the user allowed, stored per plugin
//! in the state directory (`grants.toml`), shown on the plugin's details
//! page and in `+plugin info`, revocable at any time (a revoke
//! takes effect at once: the host deactivates the plugin and re-activates
//! it with the smaller set).

use std::collections::BTreeMap;

use hermitty_plugin_api::{Capability, GrantMode, PluginId};
use serde::{Deserialize, Serialize};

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

/// Every plugin's grants.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grants {
    /// Per plugin id.
    #[serde(default)]
    pub plugin: BTreeMap<PluginId, Vec<Grant>>,
}

impl Grants {
    /// The granted capabilities of `id`.
    pub fn of(&self, id: &PluginId) -> Vec<Capability> {
        self.plugin
            .get(id)
            .map(|g| g.iter().map(|g| g.capability.clone()).collect())
            .unwrap_or_default()
    }

    /// Records a grant (replacing an equal capability's).
    pub fn grant(&mut self, id: &PluginId, grant: Grant) {
        let list = self.plugin.entry(id.clone()).or_default();
        list.retain(|g| g.capability != grant.capability);
        list.push(grant);
    }

    /// Revokes one capability; `true` if it was granted.
    pub fn revoke(&mut self, id: &PluginId, cap: &Capability) -> bool {
        let Some(list) = self.plugin.get_mut(id) else {
            return false;
        };
        let before = list.len();
        list.retain(|g| &g.capability != cap);
        before != list.len()
    }

    /// Forgets a plugin (uninstall).
    pub fn forget(&mut self, id: &PluginId) {
        self.plugin.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_revoke_round_trip() {
        let id = PluginId::parse("dev.example.x").unwrap();
        let mut g = Grants::default();
        g.grant(
            &id,
            Grant {
                capability: Capability::ScrollbackRead,
                how: GrantHow::Individual,
                at: 1,
            },
        );
        let text = toml::to_string(&g).unwrap();
        let back: Grants = toml::from_str(&text).unwrap();
        assert_eq!(back, g);
        assert!(g.revoke(&id, &Capability::ScrollbackRead));
        assert!(g.of(&id).is_empty());
    }
}
