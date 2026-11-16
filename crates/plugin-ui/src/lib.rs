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
//!   trust badge, state, enable switch, grants (how and when, with
//!   **Revoke**), problems and the last lines of its log.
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
pub use page::{GrantRow, PluginEntry};

/// Seconds since the Unix epoch as `YYYY-MM-DD HH:MM UTC` (grant times on
/// the page; no time-zone database is read).
pub fn utc_text(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's
    // `civil_from_days`, public-domain algorithm description).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_dates() {
        assert_eq!(super::utc_text(0), "1970-01-01 00:00 UTC");
        assert_eq!(super::utc_text(951_782_400), "2000-02-29 00:00 UTC");
        // 2026-11-16 09:30 UTC.
        assert_eq!(super::utc_text(1_794_821_400), "2026-11-16 09:30 UTC");
    }
}
