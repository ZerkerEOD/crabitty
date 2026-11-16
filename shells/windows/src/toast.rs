//! Toast notifications (daily-driver spec 11.4). Pure code: the app user
//! model id, its per-user registration, the toast XML, the tag that makes
//! a command-finished toast replace the previous one, and the launch
//! argument that identifies a clicked toast.
//!
//! Sources (Microsoft Learn, read 2026-11-16):
//! - "Send a local app notification from other types of unpackaged apps"
//!   (MicrosoftDocs/windows-dev-docs, 2025-07-28): an unpackaged app
//!   registers its AUMID under `Software\Classes\AppUserModelId\<AUMID>`
//!   with `DisplayName` (and optionally `IconUri`), the documented hive is
//!   `HKEY_LOCAL_MACHINE`. Phase 3 writes the same values under
//!   `HKEY_CURRENT_USER` (spec 11.4: per-user, no elevation; unverified
//!   that it is honoured; on the owner's Windows checklist).
//! - "SetCurrentProcessExplicitAppUserModelID": at most 128 characters,
//!   no spaces; set before any window is shown.
//! - "Toast content schema": `<toast launch>`, `<visual><binding
//!   template="ToastGeneric">`, up to three `<text>` elements, and `<text
//!   placement="attribution">`.
//! - "ToastNotification.Tag" / "Group": a toast with the same tag and group
//!   replaces the earlier one; the tag is at most 64 characters.
//!
//! Everything shown is plain text from the core (already capped at 64 and
//! 256 characters, control characters removed, spec 11.2) and escaped here
//! for XML.

use std::collections::{HashMap, VecDeque};

use hermitty_core::notify::{DesktopNotification, NotificationId};

/// The AppUserModelID: the brand's application id (ADR 0119). Checked by
/// a test against the documented limits.
pub(crate) fn aumid() -> &'static str {
    hermitty_brand::APP_ID
}

/// Whether `id` meets the documented AUMID limits (1 to 128 characters, no
/// spaces, no control characters).
pub(crate) fn aumid_is_valid(id: &str) -> bool {
    let n = id.chars().count();
    (1..=128).contains(&n) && !id.chars().any(|c| c == ' ' || c.is_control())
}

/// The registry key (under `HKEY_CURRENT_USER`) and its values.
pub(crate) fn registration_key() -> String {
    format!(r"Software\Classes\AppUserModelId\{}", aumid())
}

/// `DisplayName`: the name toasts show as their source.
pub(crate) fn display_name() -> &'static str {
    hermitty_brand::PRODUCT_NAME
}

/// The toast group: one per process kind (all ours).
pub(crate) const GROUP: &str = "terminal";

/// XML text and attribute escaping; characters XML 1.0 does not allow are
/// dropped.
pub(crate) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// The `launch` argument of a toast: names the notification.
pub(crate) fn launch_arg(id: NotificationId) -> String {
    format!("n={}", id.0)
}

/// The notification a clicked toast's arguments name.
pub(crate) fn parse_launch_arg(args: &str) -> Option<NotificationId> {
    let n = args.strip_prefix("n=")?;
    if n.is_empty() || n.len() > 20 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok().map(NotificationId)
}

/// The toast XML: the title, the body without its last line, and the last
/// line (`in <tab title>`, spec 11.2) as the attribution.
pub(crate) fn toast_xml(n: &DesktopNotification) -> String {
    let mut lines: Vec<&str> = n.body.split('\n').collect();
    let attribution = if lines.len() > 1 { lines.pop() } else { None };
    let body = lines.join("\n");
    let mut xml = format!(
        "<toast launch=\"{}\"><visual><binding template=\"ToastGeneric\"><text>{}</text>",
        xml_escape(&launch_arg(n.id)),
        xml_escape(&n.title)
    );
    if !body.is_empty() {
        xml.push_str(&format!("<text>{}</text>", xml_escape(&body)));
    }
    if let Some(a) = attribution.filter(|a| !a.is_empty()) {
        xml.push_str(&format!(
            "<text placement=\"attribution\">{}</text>",
            xml_escape(a)
        ));
    }
    xml.push_str("</binding></visual></toast>");
    xml
}

/// How a toast is delivered for the notification's urgency (OSC 99 `u`,
/// the same 0 low / 1 normal / 2 critical scale as the freedesktop hint).
///
/// The toast schema has no urgency attribute, so the mapping uses the two
/// properties of `ToastNotification` that change delivery:
/// - low: `SuppressPopup = true` (`IToastNotification2`): no banner, the
///   toast goes straight to the notification centre, as a low-urgency
///   freedesktop notification does on most desktops;
/// - critical: `Priority = High` (`ToastNotificationPriority`,
///   `IToastNotification4`): shown ahead of default-priority toasts;
/// - normal or unset: neither.
///
/// Not used: the schema's `scenario="urgent"` ("important notifications")
/// exists only on recent Windows 11 builds and needs the user to allow it
/// per application, and `scenario="alarm"`/`"reminder"` keep the toast on
/// screen until dismissed, which a program-controlled urgency must not be
/// able to force. Sources: the property names and interfaces as the
/// `windows` crate 0.62.2 binds them; their meaning per the Microsoft
/// Learn reference pages of `ToastNotification.SuppressPopup` and
/// `ToastNotification.Priority` (not re-read for this change; unverified
/// on a real desktop, owner checklist).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Delivery {
    /// Set `SuppressPopup`.
    pub(crate) quiet: bool,
    /// Set `Priority = High`.
    pub(crate) high_priority: bool,
}

/// The [`Delivery`] for an urgency; out-of-range values count as normal.
pub(crate) fn delivery(urgency: Option<u8>) -> Delivery {
    match urgency {
        Some(0) => Delivery {
            quiet: true,
            high_priority: false,
        },
        Some(2) => Delivery {
            quiet: false,
            high_priority: true,
        },
        _ => Delivery::default(),
    }
}

/// How many shown toasts are remembered (their tags, and the objects whose
/// `Activated` handlers must stay alive).
pub(crate) const REMEMBERED: usize = 32;

/// Tags of shown toasts: a toast that replaces notification `r` takes
/// `r`'s tag, so a chain of command-finished toasts of one pane keeps one
/// tag and each replaces the last.
#[derive(Debug, Default)]
pub(crate) struct Tags {
    tags: HashMap<NotificationId, String>,
    order: VecDeque<NotificationId>,
}

impl Tags {
    /// The tag for `n` (remembered).
    pub(crate) fn tag_for(&mut self, n: &DesktopNotification) -> String {
        let tag = n
            .replaces
            .and_then(|r| self.tags.get(&r).cloned())
            .unwrap_or_else(|| n.id.0.to_string());
        self.tags.insert(n.id, tag.clone());
        self.order.push_back(n.id);
        while self.order.len() > REMEMBERED {
            if let Some(old) = self.order.pop_front() {
                self.tags.remove(&old);
            }
        }
        tag
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urgency_maps_to_delivery() {
        assert_eq!(
            delivery(Some(0)),
            Delivery {
                quiet: true,
                high_priority: false
            }
        );
        assert_eq!(delivery(Some(1)), Delivery::default());
        assert_eq!(delivery(None), Delivery::default());
        assert_eq!(
            delivery(Some(2)),
            Delivery {
                quiet: false,
                high_priority: true
            }
        );
        assert_eq!(delivery(Some(9)), Delivery::default());
    }
    use hermitty_core::layout::{PaneId, TabId, WindowId};

    fn n(id: u64, title: &str, body: &str, replaces: Option<u64>) -> DesktopNotification {
        DesktopNotification {
            id: NotificationId(id),
            title: title.into(),
            body: body.into(),
            source: (WindowId(1), TabId(2), PaneId(3)),
            replaces: replaces.map(NotificationId),
            urgency: None,
        }
    }

    #[test]
    fn the_app_id_is_a_valid_aumid() {
        assert!(aumid_is_valid(aumid()));
        assert!(!aumid_is_valid("has space"));
        assert!(!aumid_is_valid(""));
        assert!(!aumid_is_valid(&"x".repeat(129)));
        assert!(registration_key().starts_with(r"Software\Classes\AppUserModelId\"));
        assert!(registration_key().ends_with(aumid()));
    }

    #[test]
    fn xml_is_escaped() {
        let x = toast_xml(&n(
            7,
            "<b>\"hi\" & 'you'</b>\x01",
            "line one\nline <two>\nin tab & co",
            None,
        ));
        assert_eq!(
            x,
            "<toast launch=\"n=7\"><visual><binding template=\"ToastGeneric\">\
             <text>&lt;b&gt;&quot;hi&quot; &amp; &apos;you&apos;&lt;/b&gt;</text>\
             <text>line one\nline &lt;two&gt;</text>\
             <text placement=\"attribution\">in tab &amp; co</text>\
             </binding></visual></toast>"
        );
        // A one-line body is the body.
        let x = toast_xml(&n(8, "t", "in tab", None));
        assert!(x.contains("<text>in tab</text>"), "{x}");
        assert!(!x.contains("attribution"));
    }

    #[test]
    fn launch_args_round_trip_and_reject_junk() {
        assert_eq!(
            parse_launch_arg(&launch_arg(NotificationId(42))),
            Some(NotificationId(42))
        );
        for bad in ["", "n=", "n=-1", "n=1x", "x=1", "n=999999999999999999999"] {
            assert_eq!(parse_launch_arg(bad), None, "{bad}");
        }
    }

    #[test]
    fn replacement_keeps_the_first_tag() {
        let mut t = Tags::default();
        assert_eq!(t.tag_for(&n(1, "a", "b", None)), "1");
        assert_eq!(t.tag_for(&n(2, "a", "b", Some(1))), "1");
        assert_eq!(t.tag_for(&n(3, "a", "b", Some(2))), "1");
        assert_eq!(t.tag_for(&n(4, "a", "b", None)), "4");
        // Unknown (forgotten) predecessor: a tag of its own.
        assert_eq!(t.tag_for(&n(5, "a", "b", Some(999))), "5");
        for i in 10..(10 + REMEMBERED as u64 + 5) {
            t.tag_for(&n(i, "a", "b", None));
        }
        assert_eq!(t.tags.len(), REMEMBERED);
        assert!(t.tag_for(&n(100, "", "", None)).len() <= 64);
    }
}
