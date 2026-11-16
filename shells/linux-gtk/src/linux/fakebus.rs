//! Test support, not product behaviour: a tiny fake notification server
//! and settings portal on a private session bus, for the notification
//! smoke test (daily-driver spec 21). The test starts its own
//! `dbus-daemon` (no service directories, so nothing is activated) and
//! runs this in a separate process.
//!
//! - `org.freedesktop.Notifications`: `GetCapabilities` (`actions`,
//!   `body`, `body-markup`), `GetServerInformation`, `CloseNotification`
//!   and `Notify`, which logs every argument to the log file and returns
//!   an id (the `replaces_id` when one is given). The first notification
//!   is clicked 500 ms later: `ActivationToken(id, "smoke-token")` then
//!   `ActionInvoked(id, "default")`.
//! - `org.freedesktop.portal.Desktop` with `org.freedesktop.portal.Settings`
//!   `ReadOne`/`Read`: `color-scheme` = 1 (prefer dark).

use std::cell::Cell;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gio, glib};

const XML: &str = r#"<node>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities"><arg type="as" direction="out"/></method>
    <method name="GetServerInformation">
      <arg type="s" direction="out"/><arg type="s" direction="out"/>
      <arg type="s" direction="out"/><arg type="s" direction="out"/>
    </method>
    <method name="CloseNotification"><arg type="u" direction="in"/></method>
    <method name="Notify">
      <arg type="s" direction="in"/><arg type="u" direction="in"/>
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="s" direction="in"/><arg type="as" direction="in"/>
      <arg type="a{sv}" direction="in"/><arg type="i" direction="in"/>
      <arg type="u" direction="out"/>
    </method>
    <signal name="ActionInvoked"><arg type="u"/><arg type="s"/></signal>
    <signal name="ActivationToken"><arg type="u"/><arg type="s"/></signal>
    <signal name="NotificationClosed"><arg type="u"/><arg type="u"/></signal>
  </interface>
  <interface name="org.freedesktop.portal.Settings">
    <method name="ReadOne">
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="v" direction="out"/>
    </method>
    <method name="Read">
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="v" direction="out"/>
    </method>
  </interface>
</node>"#;

fn log(path: &Path, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Runs the fake services until the process is killed (at most 10
/// minutes). `log_path` receives one line per call.
pub(crate) fn run(log_path: PathBuf) -> Result<(), String> {
    let conn = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .map_err(|e| e.to_string())?;
    let node = gio::DBusNodeInfo::for_xml(XML).map_err(|e| e.to_string())?;
    let notifications = node
        .lookup_interface("org.freedesktop.Notifications")
        .ok_or("no interface")?;
    let settings = node
        .lookup_interface("org.freedesktop.portal.Settings")
        .ok_or("no interface")?;
    let next = Rc::new(Cell::new(1u32));
    let clicked = Rc::new(Cell::new(false));
    let lp = log_path.clone();
    conn.register_object("/org/freedesktop/Notifications", &notifications)
        .method_call(move |conn, _sender, _path, _iface, method, params, inv| {
            match method {
                "GetCapabilities" => {
                    let caps = vec!["actions".to_owned(), "body".into(), "body-markup".into()];
                    inv.return_value(Some(&(caps,).to_variant()));
                }
                "GetServerInformation" => {
                    inv.return_value(Some(&("smoke", "test", "0", "1.2").to_variant()));
                }
                "CloseNotification" => inv.return_value(None),
                "Notify" => {
                    let app = params.child_value(0).get::<String>().unwrap_or_default();
                    let replaces = params.child_value(1).get::<u32>().unwrap_or(0);
                    let icon = params.child_value(2).get::<String>().unwrap_or_default();
                    let summary = params.child_value(3).get::<String>().unwrap_or_default();
                    let body = params.child_value(4).get::<String>().unwrap_or_default();
                    let actions = params
                        .child_value(5)
                        .get::<Vec<String>>()
                        .unwrap_or_default();
                    let hints = glib::VariantDict::new(Some(&params.child_value(6)));
                    let entry = hints
                        .lookup::<String>("desktop-entry")
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let urgency = hints.lookup::<u8>("urgency").ok().flatten();
                    let id = if replaces != 0 {
                        replaces
                    } else {
                        let id = next.get();
                        next.set(id + 1);
                        id
                    };
                    log(
                        &lp,
                        &format!(
                            "notify id={id} app={app:?} replaces={replaces} icon={icon:?} summary={summary:?} body={body:?} actions={actions:?} desktop_entry={entry:?} urgency={urgency:?}"
                        ),
                    );
                    inv.return_value(Some(&(id,).to_variant()));
                    if !clicked.replace(true) {
                        let conn = conn.clone();
                        let lp = lp.clone();
                        glib::timeout_add_local_once(Duration::from_millis(500), move || {
                            let _ = conn.emit_signal(
                                None,
                                "/org/freedesktop/Notifications",
                                "org.freedesktop.Notifications",
                                "ActivationToken",
                                Some(&(id, "smoke-token").to_variant()),
                            );
                            let r = conn.emit_signal(
                                None,
                                "/org/freedesktop/Notifications",
                                "org.freedesktop.Notifications",
                                "ActionInvoked",
                                Some(&(id, "default").to_variant()),
                            );
                            log(&lp, &format!("clicked id={id} ok={}", r.is_ok()));
                        });
                    }
                }
                _ => inv.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", method),
            }
        })
        .build()
        .map_err(|e| e.to_string())?;
    let lp = log_path.clone();
    conn.register_object("/org/freedesktop/portal/desktop", &settings)
        .method_call(move |_conn, _sender, _path, _iface, method, params, inv| {
            let ns = params.child_value(0).get::<String>().unwrap_or_default();
            let key = params.child_value(1).get::<String>().unwrap_or_default();
            log(&lp, &format!("portal {method} {ns} {key}"));
            if ns == "org.freedesktop.appearance" && key == "color-scheme" {
                let v = glib::Variant::from_variant(&1u32.to_variant());
                inv.return_value(Some(&glib::Variant::tuple_from_iter([v])));
            } else {
                inv.return_dbus_error("org.freedesktop.portal.Error.NotFound", "unknown key");
            }
        })
        .build()
        .map_err(|e| e.to_string())?;
    for name in [
        "org.freedesktop.Notifications",
        "org.freedesktop.portal.Desktop",
    ] {
        let reply = conn
            .call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                Some(&(name, 4u32).to_variant()),
                Some(glib::VariantTy::new("(u)").expect("type")),
                gio::DBusCallFlags::NONE,
                2000,
                None::<&gio::Cancellable>,
            )
            .map_err(|e| e.to_string())?;
        log(&log_path, &format!("owned {name} {reply:?}"));
    }
    log(&log_path, "ready");
    let main_loop = glib::MainLoop::new(None, false);
    let ml = main_loop.clone();
    glib::timeout_add_local_once(Duration::from_secs(600), move || ml.quit());
    main_loop.run();
    Ok(())
}
