//! The single source of product naming.
//!
//! Every user-visible name, identifier and path prefix comes from here so that a
//! rename is a change to this file alone. Nothing else in the workspace may
//! hard-code the product name.

/// Human-readable product name.
pub const PRODUCT_NAME: &str = "Hermitty";

/// Name of the main executable (no extension).
pub const BINARY_NAME: &str = "hermitty";

/// Reverse-DNS application identifier: the Wayland `app_id`, the X11
/// `WM_CLASS`, the D-Bus name and the desktop-file stem.
pub const APP_ID: &str = "io.zerkersec.Hermitty";

/// Linux only: the GTK host executable the `BINARY_NAME` launcher starts
/// when no instance is running (ADR 0126, ADR 0119 amendment). Installed
/// next to the launcher or in `<prefix>/lib/<DIR_NAME>/`; not meant to be
/// run by hand. Windows has one executable.
pub const GUI_BINARY_NAME: &str = "hermitty-gui";

/// Directory name used under the platform config, data, cache and runtime dirs.
pub const DIR_NAME: &str = "hermitty";

/// `TERM` value advertised once our terminfo entry is installed.
pub const TERM_NAME: &str = "xterm-hermitty";

/// Prefix of every environment variable the application reads or sets for
/// itself, for example `<ENV_PREFIX>_TRACE_T0_NS` (ADR 0117) and
/// `<ENV_PREFIX>_CONFIG`.
pub const ENV_PREFIX: &str = "HERMITTY";

/// Credit line shown in the About dialog and on the mobile first-open splash.
pub const CREDIT_LINE: &str = "Brought to you by Aaron Sullivan (ZerkerEOD)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_well_formed() {
        assert!(BINARY_NAME.chars().all(|c| c.is_ascii_lowercase()));
        assert_eq!(DIR_NAME, BINARY_NAME);
        assert!(APP_ID.split('.').count() >= 3);
        assert!(
            APP_ID
                .split('.')
                .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        );
        assert!(TERM_NAME.starts_with("xterm-"));
        assert_eq!(ENV_PREFIX, BINARY_NAME.to_ascii_uppercase());
    }
}
