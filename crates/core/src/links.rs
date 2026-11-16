//! Hyperlinks: OSC 8 links and URLs detected in plain text, hover and the
//! open policy (`docs/specs/daily-driver.md` section 14.2; owner spec 7:
//! "Sanitise OSC 8 link schemes").
//!
//! Opening is always the shell's (`Host::open_uri`), after the core decided
//! with [`decide`] whether to open at once, ask, or refuse. Rules:
//! - OSC 8 targets already passed vt-core's checks (length, printable
//!   ASCII, scheme allow-list).
//! - Detected URLs: `http`, `https`, `mailto`, `file` and `ftp` only,
//!   scanned on hover within one logical line, at most 2048 bytes.
//! - `file:` URIs with a host other than empty, `localhost` or this
//!   machine's name are refused; local `file:` targets are revealed in the
//!   file manager, never executed.
//! - A link whose visible text looks like a URL naming a different host
//!   than its target always asks, whatever `links.confirm` says.
//!
//! **Skeleton status.** Types fixed; [`decide`] refuses everything and
//! [`detect_urls`] finds nothing until work package WP-L.

use hermitty_config::model::LinkConfirm;

/// What to do with a click on a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenDecision {
    /// Open it now.
    Open(String),
    /// Ask first, showing this text (target, and the visible text when it
    /// differs).
    Ask(String),
    /// Reveal a local file in the file manager.
    Reveal(std::path::PathBuf),
    /// Refuse, with the reason for a banner.
    Refuse(&'static str),
}

/// A URL found in plain text: columns `start..end` of one viewport row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedUrl {
    /// First column.
    pub start: u16,
    /// One past the last column.
    pub end: u16,
    /// The URL.
    pub url: String,
}

/// Applies the open policy to `target` shown as `visible_text`.
///
/// Skeleton: refuses.
pub fn decide(target: &str, visible_text: &str, confirm: LinkConfirm) -> OpenDecision {
    let _ = (target, visible_text, confirm);
    OpenDecision::Refuse("opening links is not implemented yet")
}

/// URLs in `line` (one logical line's text) with their byte ranges.
///
/// Skeleton: none.
pub fn detect_urls(line: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let _ = line;
    Vec::new()
}
