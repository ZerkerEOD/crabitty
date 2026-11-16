//! The settings screen's model (`docs/specs/daily-driver.md` section 12).
//!
//! Generated, never hand-listed: one row per [`SETTINGS`] entry, with the
//! title and help text taken from the JSON Schema descriptions (the doc
//! comments of the config types), the widget from the schema's type,
//! range and enum values, and the apply scope from the scope table. A test
//! fails when a key has no row, so the screen cannot drift from the schema.
//! The shells render the model with native widgets (GTK widgets on Linux,
//! Win32 common controls on Windows) and write changes through
//! [`hermitty_config::edit`].
//!
//! **Skeleton status.** Types fixed; [`SettingsModel::build`] lists every
//! key with [`Widget::Unsupported`] and no text until work package WP-S.

use hermitty_config::{ApplyScope, Config, SETTINGS};

/// The input control for one key.
#[derive(Clone, Debug, PartialEq)]
pub enum Widget {
    /// A switch.
    Toggle,
    /// An integer or number in a range.
    Number {
        /// Minimum.
        min: f64,
        /// Maximum.
        max: f64,
        /// Integer only.
        integer: bool,
    },
    /// One of these values.
    Choice(Vec<String>),
    /// Free text (paths, font families as one item, separators).
    Text,
    /// A list of strings.
    TextList,
    /// `#rrggbb`, optionally unset.
    Color {
        /// The key may be unset (the theme decides).
        optional: bool,
    },
    /// The theme picker (bundled and user themes, with preview).
    Theme,
    /// The key-binding editor (every action of the registry).
    Keybinds,
    /// The profile list editor.
    Profiles,
    /// Environment variables.
    EnvMap,
    /// Not editable in Phase 3: shown read-only with "edit the file".
    Unsupported,
}

/// Which layer a value comes from (shown next to the control).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueSource {
    /// Built-in default (or the theme, for colours).
    Default,
    /// The system file.
    System,
    /// The user file (editable).
    User,
    /// A `-o` override on the command line (not editable here).
    CommandLine,
}

/// One row.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingRow {
    /// Dotted key.
    pub path: &'static str,
    /// Page (the top-level section).
    pub page: &'static str,
    /// Title (from the schema's first description sentence).
    pub title: String,
    /// Help text (the rest of the description).
    pub help: String,
    /// Control.
    pub widget: Widget,
    /// When a change applies; shown as a hint for `new-surface` and
    /// `restart`.
    pub scope: ApplyScope,
    /// Where the current value comes from.
    pub source: ValueSource,
}

/// Every row, in [`SETTINGS`] order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsModel {
    /// Rows.
    pub rows: Vec<SettingRow>,
}

impl SettingsModel {
    /// Builds the model for the current configuration.
    ///
    /// Skeleton: one row per key, unsupported widgets, empty text.
    pub fn build(config: &Config) -> Self {
        let _ = config;
        Self {
            rows: SETTINGS
                .iter()
                .map(|s| SettingRow {
                    path: s.path,
                    page: s.path.split('.').next().unwrap_or(s.path),
                    title: String::new(),
                    help: String::new(),
                    widget: Widget::Unsupported,
                    scope: s.scope,
                    source: ValueSource::Default,
                })
                .collect(),
        }
    }

    /// Rows whose key, title or help text match `query` (the palette's
    /// fuzzy rule, spec section 6.4), best first.
    ///
    /// Skeleton: empty.
    pub fn search(&self, query: &str) -> Vec<&SettingRow> {
        let _ = query;
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_has_a_row() {
        let m = SettingsModel::build(&Config::default());
        assert_eq!(m.rows.len(), SETTINGS.len());
    }
}
