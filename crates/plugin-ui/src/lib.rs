//! The plugin dialogs and the plugins page as data (`docs/specs/plugins.md`
//! 6.6, 7.1, 7.2, 9.5), built once for both shells like the settings
//! screen's model: the GTK shell turns it into GTK widgets, the Win32 shell
//! into common controls.
//!
//! - [`wording`]: what each capability lets a plugin do, in the words the
//!   user reads, with its risk and whether it lights the indicator.
//! - [`consent`]: the install-time consent dialog (capabilities grouped by
//!   how they are granted at the plugin's trust level; individually
//!   confirmed ones unchecked by default) and the first-use dialog.
//! - [`page`]: the plugins page: one entry per installed plugin with its
//!   trust, what it is doing, enable switch, permissions (how and when,
//!   with **Revoke** where a grant can be revoked), problems and the last
//!   lines of its log; the parts of one plugin merged into one card.
//! - [`install`]: "Install from file" with the tool's installer path.
//! - [`admin`]: where the page reads grants and logs and how it revokes
//!   ([`admin::PluginAdmin`]); a file-backed implementation over
//!   `grants.toml` (`plugin-package::grants`).
//!
//! Every string that comes from a manifest (names, publishers,
//! descriptions, scopes) is attacker-controlled and goes through the
//! core's sanitiser before it reaches a widget.

#![forbid(unsafe_code)]

pub mod admin;
pub mod consent;
pub mod install;
pub mod page;
pub mod wording;

pub use admin::{GrantsFile, MemoryAdmin, PluginAdmin, WithLogs};
pub use consent::{ConsentGroup, ConsentRow, FirstUse, InstallConsent};
pub use page::{GrantRow, PermissionRow, PluginCard, PluginEntry};
