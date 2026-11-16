//! Local desktop notifications (`docs/specs/daily-driver.md` section 11;
//! owner spec 5.10, local part only).
//!
//! The core decides whether and what to notify ([`NotifyPolicy`],
//! [`RateLimiter`]); the shell only delivers a [`DesktopNotification`]
//! through [`Host::show_notification`](crate::Host::show_notification)
//! (Linux: `org.freedesktop.Notifications` over the session bus, or the
//! notification portal inside Flatpak; Windows: a toast) and reports a
//! click back with the [`NotificationId`]. Phase 4 and 5 add the rules
//! engine and remote channels behind the same event types; this module is
//! the "desktop" channel and its client-side policy.
//!
//! **Skeleton status.** Types and the policy inputs are fixed;
//! [`NotifyPolicy::decide`] says [`Decision::Drop`] and the limiter
//! allows nothing until work package WP-N.

use std::time::{Duration, Instant};

use crate::layout::{PaneId, TabId, WindowId};

/// What triggered a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// OSC 9, OSC 99 or OSC 777 from the program.
    Program {
        /// Title (empty for OSC 9).
        title: String,
        /// Body.
        body: String,
    },
    /// BEL (`notifications.bell`).
    Bell,
    /// A command ran at least `notifications.command_finished_seconds`
    /// (OSC 133 C to D, timed by the terminal's clock).
    CommandFinished {
        /// How long it ran.
        duration: Duration,
        /// Exit status from `OSC 133 ; D ; n`, if the shell sent one.
        exit_code: Option<i32>,
    },
}

/// Identifies one shown notification, for activation and replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NotificationId(pub u64);

/// What the shell shows. Every string is plain text: the shell escapes it
/// for the platform (freedesktop body markup, toast XML).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopNotification {
    /// Identity.
    pub id: NotificationId,
    /// Summary line: the program's title, else the tab's title (at most 64
    /// characters, control characters removed).
    pub title: String,
    /// Body (at most 256 characters).
    pub body: String,
    /// Which pane it is about (`From: <tab title>` is part of the body).
    pub source: (WindowId, TabId, PaneId),
    /// Replace an earlier notification of the same pane instead of adding
    /// one (the command-finished case).
    pub replaces: Option<NotificationId>,
}

/// Whether the user can see the pane now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visibility {
    /// The window has keyboard focus.
    pub window_focused: bool,
    /// The pane's tab is the selected tab of its window.
    pub tab_selected: bool,
}

/// The policy's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Show it.
    Show(DesktopNotification),
    /// Not now (policy, focus or rate limit).
    Drop,
}

/// Client-side policy from `[notifications]`.
#[derive(Clone, Debug, PartialEq)]
pub struct NotifyPolicy {
    /// The config section.
    pub config: hermitty_config::model::Notifications,
}

impl NotifyPolicy {
    /// Decides for one trigger of `pane` (spec section 11.2: enabled and
    /// per-trigger switches, the focus rule, then the rate limiter).
    ///
    /// Skeleton: [`Decision::Drop`].
    pub fn decide(
        &self,
        trigger: &Trigger,
        source: (WindowId, TabId, PaneId),
        tab_title: &str,
        visibility: Visibility,
        limiter: &mut RateLimiter,
        now: Instant,
    ) -> Decision {
        let _ = (trigger, source, tab_title, visibility, limiter, now);
        Decision::Drop
    }
}

/// Token buckets: per pane (burst 3, one token per 10 s) and per process
/// (10 per minute), plus duplicate suppression (same title and body from
/// the same pane within 5 s). Spec section 11.3.
#[derive(Clone, Debug, Default)]
pub struct RateLimiter {
    _state: (),
}

impl RateLimiter {
    /// Takes a token for `pane` if one is available.
    ///
    /// Skeleton: `false`.
    pub fn allow(&mut self, pane: PaneId, key: u64, now: Instant) -> bool {
        let _ = (pane, key, now);
        false
    }
}
