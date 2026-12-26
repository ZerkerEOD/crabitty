//! The plugin contract shared by the host, the tools and the SDKs
//! (`docs/specs/plugins.md`, ADR 0127).
//!
//! - `wit/` (next to this crate's manifest) holds the WIT package, the
//!   public API. [`API_VERSION`] is its version.
//! - [`id`]: plugin and action identifiers.
//! - [`capability`]: what a plugin may ask for, how risky it is and how each
//!   is granted.
//! - [`trust`]: trust levels and what each may request.
//! - [`manifest`]: `plugin.toml`, parsed with hard bounds (hostile input).
//! - [`bus`]: event-bus type patterns (`events.read`, `events2`).
//! - [`version`]: API compatibility ranges.
//! - [`index`]: the manifest index the GUI reads after its first frame.
//!
//! This crate has no WebAssembly runtime and no I/O beyond reading and
//! writing the index file, so the launcher and the core may link it.

#![forbid(unsafe_code)]

pub mod bus;
pub mod capability;
pub mod id;
pub mod index;
pub mod manifest;
pub mod trust;
pub mod version;

pub use capability::{Capability, CapabilityError, GrantMode, Risk};
pub use id::{ActionName, IdError, PluginId};
pub use manifest::{Manifest, ManifestError, PluginKind};
pub use trust::TrustLevel;
pub use version::{API_VERSION, ApiRange};

/// The WIT package name, `<namespace>:plugin` (spec 6.1).
pub fn wit_package() -> String {
    format!("{}:plugin", crabitty_brand::WIT_NAMESPACE)
}

/// The fully qualified name of a WIT interface of this API version, as a
/// component imports or exports it: `<namespace>:plugin/<name>@<version>`.
pub fn wit_interface(name: &str) -> String {
    format!("{}/{name}@{API_VERSION}", wit_package())
}

/// The WIT source files, embedded for tools that check plugins (the
/// `+plugin check` subcommand) and for the API-freeze test.
pub const WIT_FILES: &[(&str, &str)] = &[
    ("types.wit", include_str!("../wit/types.wit")),
    ("terminal.wit", include_str!("../wit/terminal.wit")),
    ("events.wit", include_str!("../wit/events.wit")),
    ("ui.wit", include_str!("../wit/ui.wit")),
    ("ui2.wit", include_str!("../wit/ui2.wit")),
    ("ui3.wit", include_str!("../wit/ui3.wit")),
    ("services.wit", include_str!("../wit/services.wit")),
    ("service.wit", include_str!("../wit/service.wit")),
    ("remote.wit", include_str!("../wit/remote.wit")),
    ("terminal2.wit", include_str!("../wit/terminal2.wit")),
    ("windows.wit", include_str!("../wit/windows.wit")),
    ("views.wit", include_str!("../wit/views.wit")),
    ("capture.wit", include_str!("../wit/capture.wit")),
    ("hosts.wit", include_str!("../wit/hosts.wit")),
    ("worlds.wit", include_str!("../wit/worlds.wit")),
];

/// The worlds of the package. `plugin` and `service` are the 1.0 worlds;
/// `plugin-ext` and `service-ext` add the API 1.1 interfaces (remote-sessions
/// spec 16.2); `plugin-ext2` and `service-ext2` add the API 1.2 interfaces
/// (windows and starting sessions); `plugin-ext3` and `service-ext3` add the
/// API 1.3 interfaces (views, capture of command output, channels to a
/// host); `plugin-ext4` and `service-ext4` add the API 1.4 interface (where
/// a pane runs); `service-ext5` adds the API 1.5 interfaces of services
/// only (folder listings with times, running programs by name);
/// `plugin-ext6` and `service-ext6` add the API 1.6 interfaces (files one
/// plugin publishes for another, quiet channels to a host, ssh panes,
/// profiles with ssh facts, what the terminal knows about a pane's
/// connection, which hit a view's search page selects first);
/// `plugin-ext7` and `service-ext7` add the API 1.7 interface (an icon and
/// a short text for a status item); `plugin-ext8` and `service-ext8` add
/// those of API 1.8 (the icon `branch`; for services also the plugin's own
/// program in a pane and the state of a pane's repository) and are what
/// the SDKs build for.
pub mod worlds {
    /// Components, API 1.0.
    pub const PLUGIN: &str = "plugin";
    /// Services, API 1.0.
    pub const SERVICE: &str = "service";
    /// Components, API 1.1.
    pub const PLUGIN_EXT: &str = "plugin-ext";
    /// Services, API 1.1.
    pub const SERVICE_EXT: &str = "service-ext";
    /// Components, API 1.2.
    pub const PLUGIN_EXT2: &str = "plugin-ext2";
    /// Services, API 1.2.
    pub const SERVICE_EXT2: &str = "service-ext2";
    /// Components, API 1.3.
    pub const PLUGIN_EXT3: &str = "plugin-ext3";
    /// Services, API 1.3.
    pub const SERVICE_EXT3: &str = "service-ext3";
    /// Components, API 1.4.
    pub const PLUGIN_EXT4: &str = "plugin-ext4";
    /// Services, API 1.4.
    pub const SERVICE_EXT4: &str = "service-ext4";
    /// Services, API 1.5.
    pub const SERVICE_EXT5: &str = "service-ext5";
    /// Components, API 1.6.
    pub const PLUGIN_EXT6: &str = "plugin-ext6";
    /// Services, API 1.6.
    pub const SERVICE_EXT6: &str = "service-ext6";
    /// Components, API 1.7.
    pub const PLUGIN_EXT7: &str = "plugin-ext7";
    /// Services, API 1.7.
    pub const SERVICE_EXT7: &str = "service-ext7";
    /// Components, API 1.8.
    pub const PLUGIN_EXT8: &str = "plugin-ext8";
    /// Services, API 1.8.
    pub const SERVICE_EXT8: &str = "service-ext8";
    /// The newest world for components: what the host serves.
    pub const NEWEST_PLUGIN: &str = PLUGIN_EXT8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_wit_file_declares_this_version() {
        let decl = format!("package {}@{API_VERSION};", wit_package());
        for (name, text) in WIT_FILES {
            assert!(text.contains(&decl), "{name} does not declare {decl}");
        }
    }

    #[test]
    fn every_wit_file_is_embedded() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("wit");
        let mut on_disk: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".wit"))
            .collect();
        on_disk.sort();
        let mut embedded: Vec<String> = WIT_FILES.iter().map(|(n, _)| (*n).to_owned()).collect();
        embedded.sort();
        assert_eq!(on_disk, embedded);
    }

    #[test]
    fn interface_names() {
        assert_eq!(
            wit_interface("guest"),
            format!(
                "{}:plugin/guest@{API_VERSION}",
                crabitty_brand::WIT_NAMESPACE
            )
        );
    }
}
