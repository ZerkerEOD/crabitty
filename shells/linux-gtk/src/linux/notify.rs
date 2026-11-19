//! Local desktop notifications (daily-driver spec 11.4) through GIO's
//! D-Bus client (no new dependency; `gtk4` re-exports `gio`).
//!
//! - The session bus is connected lazily, on the first notification the
//!   core's policy approved, which is never before the first frame.
//!   Connecting is asynchronous; notifications that arrive meanwhile are
//!   queued (at most [`QUEUE`]).
//! - Outside a sandbox: `org.freedesktop.Notifications.Notify` (Desktop
//!   Notifications Specification 1.2) with `app_name` = product name,
//!   `app_icon` = app id, hints `desktop-entry` = app id and `urgency` =
//!   1 (normal), and the action `default`. `GetCapabilities` is asked
//!   once: when the server lists `body-markup` it interprets `<` and `&`
//!   in the body, so the body is escaped (the summary is never markup).
//!   `ActionInvoked(id, "default")` is a click; `ActivationToken(id,
//!   token)`, sent by 1.2 servers just before it, is kept for the window
//!   activation. `NotificationClosed` forgets the id. A command-finished
//!   notification that replaces an earlier one passes its server id as
//!   `replaces_id`.
//! - Inside Flatpak (`/.flatpak-info` exists): the notification portal
//!   (`org.freedesktop.portal.Notification.AddNotification` with a
//!   string id, `ActionInvoked(id, action, parameter)` for clicks).
//! - A missing bus or notification service fails quietly: nothing is
//!   shown, nothing is printed, the terminal is unaffected.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use crabitty_core::notify::{DesktopNotification, NotificationId};
use gtk4::prelude::*;
use gtk4::{gio, glib};

/// Notifications queued while the bus connects.
const QUEUE: usize = 16;
/// D-Bus call timeout.
const CALL_TIMEOUT_MS: i32 = 5000;

const FDO_NAME: &str = "org.freedesktop.Notifications";
const FDO_PATH: &str = "/org/freedesktop/Notifications";
const FDO_IFACE: &str = "org.freedesktop.Notifications";
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_IFACE: &str = "org.freedesktop.portal.Notification";
/// The portal's action for a click on the notification itself.
const PORTAL_DEFAULT_ACTION: &str = "app.default";

/// Called on the UI thread for a click: which notification, and the
/// activation token the server sent with it.
pub(crate) type Clicked = Rc<dyn Fn(NotificationId, Option<String>)>;

/// Escapes text for a server that interprets body markup (the subset of
/// XML the specification allows): `&`, `<`, `>`, `'` and `"`.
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

/// The `Notify` arguments: `(susssasa{sv}i)`.
pub(crate) fn notify_args(
    n: &DesktopNotification,
    replaces_id: u32,
    markup: bool,
) -> glib::Variant {
    let hints = glib::VariantDict::new(None);
    hints.insert_value("desktop-entry", &crabitty_brand::APP_ID.to_variant());
    // The freedesktop urgency levels 0 (low), 1 (normal) and 2 (critical)
    // are the ones a program can ask for with OSC 99 `u=`.
    let urgency = n.urgency.filter(|u| *u <= 2).unwrap_or(1);
    hints.insert_value("urgency", &urgency.to_variant());
    let body = if markup {
        escape_markup(&n.body)
    } else {
        n.body.clone()
    };
    glib::Variant::tuple_from_iter([
        crabitty_brand::PRODUCT_NAME.to_variant(),
        replaces_id.to_variant(),
        crabitty_brand::APP_ID.to_variant(),
        n.title.to_variant(),
        body.to_variant(),
        vec!["default".to_owned(), "Show".to_owned()].to_variant(),
        hints.end(),
        (-1i32).to_variant(),
    ])
}

/// The portal's id for one of our notifications (stable per id, so a
/// replacement reuses it).
pub(crate) fn portal_id(id: NotificationId) -> String {
    format!("n{}", id.0)
}

/// `AddNotification` arguments: `(sa{sv})`. The portal shows plain text.
pub(crate) fn portal_args(n: &DesktopNotification, id: &str) -> glib::Variant {
    let d = glib::VariantDict::new(None);
    d.insert_value("title", &n.title.to_variant());
    d.insert_value("body", &n.body.to_variant());
    d.insert_value("priority", &"normal".to_variant());
    d.insert_value("default-action", &PORTAL_DEFAULT_ACTION.to_variant());
    glib::Variant::tuple_from_iter([id.to_variant(), d.end()])
}

/// Whether this process runs inside Flatpak.
pub(crate) fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

enum Conn {
    Idle,
    Connecting(Vec<DesktopNotification>),
    Ready {
        conn: gio::DBusConnection,
        markup: bool,
    },
    Failed,
}

struct Inner {
    conn: Conn,
    portal: bool,
    by_server: HashMap<u32, NotificationId>,
    by_ours: HashMap<NotificationId, u32>,
    tokens: HashMap<u32, String>,
    clicked: Clicked,
    subscriptions: Vec<gio::SignalSubscription>,
}

/// The desktop notification sink of the process.
pub(crate) struct Notifier {
    inner: Rc<RefCell<Inner>>,
}

impl Notifier {
    /// Nothing is connected until the first [`show`](Self::show).
    pub(crate) fn new(clicked: Clicked) -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                conn: Conn::Idle,
                portal: in_flatpak(),
                by_server: HashMap::new(),
                by_ours: HashMap::new(),
                tokens: HashMap::new(),
                clicked,
                subscriptions: Vec::new(),
            })),
        }
    }

    /// Shows `n` (or queues it while the bus connects).
    pub(crate) fn show(&self, n: &DesktopNotification) {
        let ready = {
            let mut inner = self.inner.borrow_mut();
            match &mut inner.conn {
                Conn::Idle => {
                    inner.conn = Conn::Connecting(vec![n.clone()]);
                    None
                }
                Conn::Connecting(q) => {
                    if q.len() < QUEUE {
                        q.push(n.clone());
                    }
                    return;
                }
                Conn::Ready { conn, markup } => Some((conn.clone(), *markup)),
                Conn::Failed => return,
            }
        };
        match ready {
            Some((conn, markup)) => send(&self.inner, &conn, markup, n),
            None => connect(Rc::downgrade(&self.inner)),
        }
    }

    /// Unsubscribes (process exit).
    pub(crate) fn shutdown(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.subscriptions.clear();
        inner.conn = Conn::Failed;
    }
}

fn connect(weak: Weak<RefCell<Inner>>) {
    gio::bus_get(
        gio::BusType::Session,
        None::<&gio::Cancellable>,
        move |res| {
            let Some(inner) = weak.upgrade() else { return };
            let conn = match res {
                Ok(c) => c,
                Err(_) => {
                    inner.borrow_mut().conn = Conn::Failed;
                    return;
                }
            };
            subscribe(&inner, &conn);
            let portal = inner.borrow().portal;
            if portal {
                ready(&inner, conn, false);
                return;
            }
            let weak = Rc::downgrade(&inner);
            let c2 = conn.clone();
            conn.call(
                Some(FDO_NAME),
                FDO_PATH,
                FDO_IFACE,
                "GetCapabilities",
                None,
                Some(glib::VariantTy::new("(as)").expect("type")),
                gio::DBusCallFlags::NONE,
                CALL_TIMEOUT_MS,
                None::<&gio::Cancellable>,
                move |res| {
                    let Some(inner) = weak.upgrade() else { return };
                    let markup = res
                        .ok()
                        .and_then(|v| v.get::<(Vec<String>,)>())
                        .is_some_and(|(caps,)| caps.iter().any(|c| c == "body-markup"));
                    ready(&inner, c2, markup);
                },
            );
        },
    );
}

fn ready(inner: &Rc<RefCell<Inner>>, conn: gio::DBusConnection, markup: bool) {
    let queued = match std::mem::replace(
        &mut inner.borrow_mut().conn,
        Conn::Ready {
            conn: conn.clone(),
            markup,
        },
    ) {
        Conn::Connecting(q) => q,
        _ => Vec::new(),
    };
    for n in &queued {
        send(inner, &conn, markup, n);
    }
}

fn subscribe(inner: &Rc<RefCell<Inner>>, conn: &gio::DBusConnection) {
    let portal = inner.borrow().portal;
    let mut subs = Vec::new();
    if portal {
        let weak = Rc::downgrade(inner);
        subs.push(conn.subscribe_to_signal(
            Some(PORTAL_NAME),
            Some(PORTAL_IFACE),
            Some("ActionInvoked"),
            Some(PORTAL_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |sig: gio::DBusSignalRef<'_>| {
                let params = sig.parameters;
                let Some(inner) = weak.upgrade() else { return };
                let Some((id, action)) = params
                    .try_child_value(0)
                    .and_then(|a| a.get::<String>())
                    .zip(params.try_child_value(1).and_then(|a| a.get::<String>()))
                else {
                    return;
                };
                if action != PORTAL_DEFAULT_ACTION {
                    return;
                }
                let ours = id
                    .strip_prefix('n')
                    .and_then(|n| n.parse().ok())
                    .map(NotificationId);
                let clicked = inner.borrow().clicked.clone();
                if let Some(ours) = ours {
                    clicked(ours, None);
                }
            },
        ));
    } else {
        let weak = Rc::downgrade(inner);
        subs.push(conn.subscribe_to_signal(
            Some(FDO_NAME),
            Some(FDO_IFACE),
            Some("ActivationToken"),
            Some(FDO_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |sig: gio::DBusSignalRef<'_>| {
                let params = sig.parameters;
                let Some(inner) = weak.upgrade() else { return };
                if let Some((id, token)) = params.get::<(u32, String)>() {
                    let mut i = inner.borrow_mut();
                    if i.by_server.contains_key(&id) && token.len() <= 4096 {
                        i.tokens.insert(id, token);
                    }
                }
            },
        ));
        let weak = Rc::downgrade(inner);
        subs.push(conn.subscribe_to_signal(
            Some(FDO_NAME),
            Some(FDO_IFACE),
            Some("ActionInvoked"),
            Some(FDO_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |sig: gio::DBusSignalRef<'_>| {
                let params = sig.parameters;
                let Some(inner) = weak.upgrade() else { return };
                let Some((id, action)) = params.get::<(u32, String)>() else {
                    return;
                };
                if action != "default" {
                    return;
                }
                let (ours, token, clicked) = {
                    let mut i = inner.borrow_mut();
                    let token = i.tokens.remove(&id);
                    (i.by_server.get(&id).copied(), token, i.clicked.clone())
                };
                if let Some(ours) = ours {
                    clicked(ours, token);
                }
            },
        ));
        let weak = Rc::downgrade(inner);
        subs.push(conn.subscribe_to_signal(
            Some(FDO_NAME),
            Some(FDO_IFACE),
            Some("NotificationClosed"),
            Some(FDO_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |sig: gio::DBusSignalRef<'_>| {
                let params = sig.parameters;
                let Some(inner) = weak.upgrade() else { return };
                if let Some((id, _reason)) = params.get::<(u32, u32)>() {
                    let mut i = inner.borrow_mut();
                    // A click's ActionInvoked comes before the close; the
                    // click handler has run by now.
                    if let Some(ours) = i.by_server.remove(&id) {
                        i.by_ours.remove(&ours);
                    }
                    i.tokens.remove(&id);
                }
            },
        ));
    }
    inner.borrow_mut().subscriptions = subs;
}

fn send(
    inner: &Rc<RefCell<Inner>>,
    conn: &gio::DBusConnection,
    markup: bool,
    n: &DesktopNotification,
) {
    let portal = inner.borrow().portal;
    if portal {
        let id = portal_id(n.replaces.unwrap_or(n.id));
        // The portal replaces a notification with the same id; keep the
        // click mapped to the newest one.
        conn.call(
            Some(PORTAL_NAME),
            PORTAL_PATH,
            PORTAL_IFACE,
            "AddNotification",
            Some(&portal_args(n, &id)),
            None,
            gio::DBusCallFlags::NONE,
            CALL_TIMEOUT_MS,
            None::<&gio::Cancellable>,
            |_| {},
        );
        return;
    }
    let replaces_id = n
        .replaces
        .and_then(|r| inner.borrow().by_ours.get(&r).copied())
        .unwrap_or(0);
    let weak = Rc::downgrade(inner);
    let ours = n.id;
    let replaced = n.replaces;
    conn.call(
        Some(FDO_NAME),
        FDO_PATH,
        FDO_IFACE,
        "Notify",
        Some(&notify_args(n, replaces_id, markup)),
        Some(glib::VariantTy::new("(u)").expect("type")),
        gio::DBusCallFlags::NONE,
        CALL_TIMEOUT_MS,
        None::<&gio::Cancellable>,
        move |res| {
            let Some(inner) = weak.upgrade() else { return };
            let Some((server,)) = res.ok().and_then(|v| v.get::<(u32,)>()) else {
                return;
            };
            let mut i = inner.borrow_mut();
            if let Some(r) = replaced
                && let Some(old) = i.by_ours.remove(&r)
            {
                i.by_server.remove(&old);
            }
            i.by_server.insert(server, ours);
            i.by_ours.insert(ours, server);
        },
    );
}

#[cfg(test)]
mod tests {
    use crabitty_core::layout::{PaneId, TabId, WindowId};

    use super::*;

    fn sample(body: &str) -> DesktopNotification {
        DesktopNotification {
            id: NotificationId(7),
            title: "Build <done> & dusted".into(),
            body: body.into(),
            source: (WindowId(1), TabId(2), PaneId(3)),
            replaces: None,
            urgency: None,
        }
    }

    #[test]
    fn markup_is_escaped() {
        assert_eq!(
            escape_markup("<b>x</b> & \"y\" 'z'"),
            "&lt;b&gt;x&lt;/b&gt; &amp; &quot;y&quot; &apos;z&apos;"
        );
        assert_eq!(escape_markup("plain"), "plain");
    }

    #[test]
    fn notify_arguments_follow_the_specification() {
        let v = notify_args(&sample("a <i>b</i>\nin tab"), 42, true);
        assert_eq!(v.type_().as_str(), "(susssasa{sv}i)");
        let (app, replaces, icon, summary, body, actions, _hints, timeout) = v
            .get::<(
                String,
                u32,
                String,
                String,
                String,
                Vec<String>,
                glib::VariantDict,
                i32,
            )>()
            .expect("shape");
        assert_eq!(app, crabitty_brand::PRODUCT_NAME);
        assert_eq!(replaces, 42);
        assert_eq!(icon, crabitty_brand::APP_ID);
        // The summary is never markup; the body is escaped for a markup
        // server.
        assert_eq!(summary, "Build <done> & dusted");
        assert_eq!(body, "a &lt;i&gt;b&lt;/i&gt;\nin tab");
        assert_eq!(actions, ["default", "Show"]);
        assert_eq!(timeout, -1);
        let hints = v.child_value(6);
        let d = glib::VariantDict::new(Some(&hints));
        assert_eq!(
            d.lookup::<String>("desktop-entry")
                .ok()
                .flatten()
                .as_deref(),
            Some(crabitty_brand::APP_ID)
        );
        assert_eq!(d.lookup::<u8>("urgency").ok().flatten(), Some(1));
        // Without body markup the text goes as it is.
        let plain = notify_args(&sample("a <i>"), 0, false);
        assert_eq!(
            plain.child_value(4).get::<String>().as_deref(),
            Some("a <i>")
        );
    }

    #[test]
    fn portal_arguments() {
        let v = portal_args(&sample("x"), &portal_id(NotificationId(7)));
        assert_eq!(v.type_().as_str(), "(sa{sv})");
        assert_eq!(v.child_value(0).get::<String>().as_deref(), Some("n7"));
        let d = glib::VariantDict::new(Some(&v.child_value(1)));
        assert_eq!(
            d.lookup::<String>("default-action")
                .ok()
                .flatten()
                .as_deref(),
            Some(PORTAL_DEFAULT_ACTION)
        );
    }
}
