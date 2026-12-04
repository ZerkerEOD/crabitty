//! Desktop notifications in Notification Centre, the part that needs no
//! AppKit: the identifier of a notification request and what it shows. `mac::notify` hands them to the system's
//! `UNUserNotificationCenter`.
//!
//! - The identifier is the application id and the core's notification
//!   number (`<APP_ID>.notification.<n>`); a click names it back.
//! - The title is the core's title; the body its body (the last line names
//!   the tab, `in <tab title>`). Both are plain text, which Notification
//!   Centre shows as plain text.
//! - Urgency 0 (low) is delivered without a sound; anything else with the
//!   default sound. The system decides banners, lists and Focus.

use crabitty_core::notify::{DesktopNotification, NotificationId};

const PART: &str = ".notification.";

/// The request identifier of notification `id`.
pub(crate) fn request_id(id: NotificationId) -> String {
    format!("{}{PART}{}", crabitty_brand::APP_ID, id.0)
}

/// The notification a request identifier names, if it is one of ours.
pub(crate) fn parse_request_id(s: &str) -> Option<NotificationId> {
    let n = s.strip_prefix(crabitty_brand::APP_ID)?.strip_prefix(PART)?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok().map(NotificationId)
}

/// What a notification request shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Content {
    /// The title.
    pub title: String,
    /// The body.
    pub body: String,
    /// The default sound.
    pub sound: bool,
    /// The request this one replaces (removed from the list first).
    pub replaces: Option<String>,
}

/// The request for `n`.
pub(crate) fn content(n: &DesktopNotification) -> Content {
    Content {
        title: n.title.clone(),
        body: n.body.clone(),
        sound: n.urgency != Some(0),
        replaces: n.replaces.map(request_id),
    }
}

/// What the system answered, as a line for the probe and for standard
/// error: "authorised", "denied", "not asked yet" and the rest of
/// `UNAuthorizationStatus` (UNNotificationSettings.h: 0 not determined,
/// 1 denied, 2 authorised, 3 provisional, 4 ephemeral).
pub(crate) fn status_text(status: isize) -> &'static str {
    match status {
        0 => "not asked yet",
        1 => "denied",
        2 => "authorised",
        3 => "provisional",
        4 => "ephemeral",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_core::layout::{PaneId, TabId, WindowId};

    #[test]
    fn request_ids_round_trip_and_reject_others() {
        let id = NotificationId(42);
        let s = request_id(id);
        assert!(s.starts_with(crabitty_brand::APP_ID));
        assert_eq!(parse_request_id(&s), Some(id));
        assert_eq!(parse_request_id("other.app.notification.1"), None);
        assert_eq!(parse_request_id(&format!("{s}x")), None);
        assert_eq!(
            parse_request_id(&format!("{}{PART}", crabitty_brand::APP_ID)),
            None
        );
    }

    #[test]
    fn content_follows_the_core() {
        let n = DesktopNotification {
            id: NotificationId(2),
            title: "make".into(),
            body: "Finished\nin build".into(),
            source: (WindowId(1), TabId(1), PaneId(1)),
            replaces: Some(NotificationId(1)),
            urgency: Some(0),
        };
        let c = content(&n);
        assert_eq!(c.title, "make");
        assert_eq!(c.body, "Finished\nin build");
        assert!(!c.sound);
        assert_eq!(c.replaces, Some(request_id(NotificationId(1))));
        assert_eq!(status_text(2), "authorised");
        assert_eq!(status_text(9), "unknown");
    }
}
