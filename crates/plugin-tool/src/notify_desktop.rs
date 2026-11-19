//! `notify-desktop` (internal): shows one desktop notification for the
//! session daemon when no client is attached (`docs/specs/remote-sessions.md`
//! 14.4). The daemon links no GIO, so it starts this helper once per
//! notification.
//!
//! Reads one request in `crabitty_notify::desktop_helper`'s format from
//! standard input (bounded: at most [`REQUEST_MAX`] bytes are read, more is
//! refused) and calls `org.freedesktop.Notifications.Notify` on the session
//! bus (`DBUS_SESSION_BUS_ADDRESS`, else `$XDG_RUNTIME_DIR/bus`; never
//! autolaunched, and the service is not D-Bus-activated by us) through GIO's
//! D-Bus client. The interface is the freedesktop.org Desktop
//! Notifications Specification, version 1.2
//! (specifications.freedesktop.org/notification-spec/1.2/, read
//! 2026-11-16): `Notify(app_name s, replaces_id u, app_icon s, summary s,
//! body s, actions as, hints a{sv}, expire_timeout i) -> u`, the hints
//! `urgency` (a byte: 0 low, 1 normal, 2 critical) and `desktop-entry`, and
//! `GetCapabilities` (`body-markup`: the server interprets a subset of
//! XML in the body, so the body is escaped). `GNotification` is not used:
//! it needs a registered application and a desktop file.
//!
//! - The summary and body are untrusted (titles and output from panes):
//!   control characters other than a newline in the body become spaces,
//!   and the body is escaped when the server takes markup. No actions
//!   are offered (this process exits at once; clicks are the GUI's).
//! - Status 1 (no notification service): no session bus, or no owner of
//!   `org.freedesktop.Notifications`. Status 2 (failed): anything else,
//!   including a request that does not decode or is over its caps.
//!
//! Exit status (the `net-fetch` convention): 0 when a response was
//! written, 1 when standard input or output failed, 2 for arguments.

use std::io::Write as _;
use std::process::ExitCode;

use crabitty_notify::desktop_helper::{self, BODY_MAX, DesktopResponse, DesktopStatus, TITLE_MAX};

use crate::secret::{clip, read_bounded};

/// The longest well-formed request.
pub const REQUEST_MAX: usize = 4 + 4 + TITLE_MAX + 4 + BODY_MAX + 1;

fn reply(status: DesktopStatus, message: impl Into<String>) -> DesktopResponse {
    DesktopResponse {
        status,
        message: clip(message.into(), BODY_MAX),
    }
}

/// Control characters become spaces (a newline survives where `keep_nl`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by the Linux path
pub(crate) fn plain(s: &str, keep_nl: bool) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && !(keep_nl && c == '\n') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Escapes text for a server that interprets body markup: `&`, `<`, `>`,
/// `'` and `"`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by the Linux path
pub(crate) fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&apos;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// Answers one encoded request (`None` input: over the cap).
pub(crate) fn answer(input: Option<&[u8]>) -> DesktopResponse {
    let Some(input) = input else {
        return reply(
            DesktopStatus::Failed,
            format!("bad request: longer than {REQUEST_MAX} bytes"),
        );
    };
    match desktop_helper::decode_request(input) {
        Ok(req) => platform::show(&req),
        Err(e) => reply(DesktopStatus::Failed, format!("bad request: {e}")),
    }
}

/// `notify-desktop`: request on standard input, response on standard
/// output.
pub fn main(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: notify-desktop < request");
        return ExitCode::from(2);
    }
    let Ok(input) = read_bounded(std::io::stdin().lock(), REQUEST_MAX) else {
        return ExitCode::from(1);
    };
    let response = answer(input.as_deref());
    let mut out = std::io::stdout().lock();
    if out
        .write_all(&desktop_helper::encode_response(&response))
        .and_then(|()| out.flush())
        .is_err()
    {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(target_os = "linux")]
mod platform {
    use crabitty_keychain::secret_service::session_address;
    use crabitty_notify::desktop_helper::{DesktopRequest, DesktopResponse, DesktopStatus};
    use gio::glib;
    use gio::prelude::*;

    use super::{escape_markup, plain, reply};

    const NAME: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";
    const IFACE: &str = "org.freedesktop.Notifications";
    const CALL_MS: i32 = 5000;

    fn failed(e: &glib::Error) -> DesktopResponse {
        if e.matches(gio::DBusError::ServiceUnknown)
            || e.matches(gio::DBusError::NameHasNoOwner)
            || e.matches(gio::DBusError::UnknownObject)
        {
            return reply(
                DesktopStatus::NoService,
                "no notification service on the session bus",
            );
        }
        reply(DesktopStatus::Failed, e.message())
    }

    /// The `Notify` arguments: `(susssasa{sv}i)`.
    pub(crate) fn notify_args(req: &DesktopRequest, markup: bool) -> glib::Variant {
        let hints = glib::VariantDict::new(None);
        hints.insert_value("desktop-entry", &crabitty_brand::APP_ID.to_variant());
        hints.insert_value("urgency", &req.urgency.min(2).to_variant());
        let body = plain(&req.body, true);
        let body = if markup { escape_markup(&body) } else { body };
        glib::Variant::tuple_from_iter([
            crabitty_brand::PRODUCT_NAME.to_variant(),
            0u32.to_variant(),
            crabitty_brand::APP_ID.to_variant(),
            plain(&req.title, false).to_variant(),
            body.to_variant(),
            Vec::<String>::new().to_variant(),
            hints.end(),
            (-1i32).to_variant(),
        ])
    }

    pub(super) fn show(req: &DesktopRequest) -> DesktopResponse {
        let Some(address) = session_address() else {
            return reply(DesktopStatus::NoService, "there is no session bus");
        };
        let bus = match gio::DBusConnection::for_address_sync(
            &address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
            None::<&gio::Cancellable>,
        ) {
            Ok(b) => b,
            Err(e) => {
                return reply(
                    DesktopStatus::NoService,
                    format!("no session bus ({})", e.message()),
                );
            }
        };
        let call = |method: &str, args: Option<&glib::Variant>, ty: &str| {
            bus.call_sync(
                Some(NAME),
                PATH,
                IFACE,
                method,
                args,
                Some(glib::VariantTy::new(ty).expect("reply type")),
                gio::DBusCallFlags::NONE,
                CALL_MS,
                None::<&gio::Cancellable>,
            )
        };
        let caps = match call("GetCapabilities", None, "(as)") {
            Ok(c) => c.child_value(0).get::<Vec<String>>().unwrap_or_default(),
            Err(e) => return failed(&e),
        };
        let markup = caps.iter().any(|c| c == "body-markup");
        let r = match call("Notify", Some(&notify_args(req, markup)), "(u)") {
            Ok(_) => reply(DesktopStatus::Shown, ""),
            Err(e) => failed(&e),
        };
        let _ = bus.flush_sync(None::<&gio::Cancellable>);
        let _ = bus.close_sync(None::<&gio::Cancellable>);
        r
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use crabitty_notify::desktop_helper::{DesktopRequest, DesktopResponse, DesktopStatus};

    /// Windows: not in Phase 5 (spec 14.4: the daemon logs instead).
    pub(super) fn show(_: &DesktopRequest) -> DesktopResponse {
        super::reply(
            DesktopStatus::NoService,
            "desktop notifications from the helper are not available on this platform",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_notify::desktop_helper::DesktopRequest;

    #[test]
    fn untrusted_text_is_plain_and_escaped() {
        assert_eq!(plain("a\u{1b}]0;x\u{7}\nb", false), "a ]0;x  b");
        assert_eq!(plain("a\nb\tc", true), "a\nb c");
        assert_eq!(escape_markup("<b>&'\""), "&lt;b&gt;&amp;&apos;&quot;");
    }

    #[test]
    fn oversize_and_hostile_requests_are_refused() {
        assert_eq!(answer(None).status, DesktopStatus::Failed);
        let ok = desktop_helper::encode_request(&DesktopRequest {
            title: "t".repeat(TITLE_MAX),
            body: "b".repeat(BODY_MAX),
            urgency: 2,
        });
        assert_eq!(ok.len(), REQUEST_MAX);
        let mut wrong = ok.clone();
        wrong[3] = b'9';
        assert_eq!(answer(Some(&wrong)).status, DesktopStatus::Failed);
        assert_eq!(
            answer(Some(&ok[..ok.len() - 1])).status,
            DesktopStatus::Failed
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notify_arguments_follow_the_specification() {
        let v = platform::notify_args(
            &DesktopRequest {
                title: "T\u{7}".into(),
                body: "<x>".into(),
                urgency: 2,
            },
            true,
        );
        assert_eq!(v.type_().as_str(), "(susssasa{sv}i)");
        assert_eq!(v.child_value(3).get::<String>().unwrap(), "T ");
        assert_eq!(v.child_value(4).get::<String>().unwrap(), "&lt;x&gt;");
        let hints = gio::glib::VariantDict::new(Some(&v.child_value(6)));
        assert_eq!(hints.lookup::<u8>("urgency").ok().flatten(), Some(2));
    }
}
