//! Profiles this plugin contributes (WIT interface `profiles`): shown in
//! the new-tab menu and the palette as `<plugin name>: <name>`, addressed
//! `<plugin-id>/<name>`.

use crate::error::{Result, r};
use crate::generated::hermitty::plugin::profiles as wit;

pub use wit::Profile;

/// A profile running `argv` (never through a shell).
pub fn profile<S: Into<String>>(
    name: impl Into<String>,
    argv: impl IntoIterator<Item = S>,
) -> Profile {
    Profile {
        name: name.into(),
        argv: argv.into_iter().map(Into::into).collect(),
        cwd: None,
        env: Vec::new(),
        keywords: String::new(),
        theme: None,
    }
}

/// Replaces every profile this plugin contributes (at most 1000); the
/// host caches them for later sessions. Capability: `profiles` and
/// `pane.open:<executable>` for each argv.
pub fn set(list: &[Profile]) -> Result<()> {
    r(wit::set_profiles(list))
}
