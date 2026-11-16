//! The system's light/dark preference (daily-driver spec 9.5): the
//! settings portal's `org.freedesktop.appearance` `color-scheme`, read
//! through GIO's D-Bus client after the first frame, and followed on
//! `SettingChanged`.
//!
//! XDG Desktop Portal, "Settings" interface: `ReadOne(namespace, key) →
//! v` (version 2); older portals only have `Read`, whose reply wraps the
//! value in one more variant. `color-scheme` is `u`: 0 no preference, 1
//! prefer dark, 2 prefer light. Without a portal nothing is reported and
//! the startup cache's last value stays in force.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};

const NAME: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

/// `color-scheme` to the core's `prefers_dark`.
pub(crate) fn prefers_dark(scheme: u32) -> Option<bool> {
    match scheme {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// The `u` inside any number of variant wrappers.
pub(crate) fn scheme_of(v: &glib::Variant) -> Option<u32> {
    let mut v = v.clone();
    for _ in 0..4 {
        if let Some(u) = v.get::<u32>() {
            return Some(u);
        }
        v = if v.is_type(glib::VariantTy::VARIANT) {
            v.as_variant()?
        } else if v.is_container() {
            v.try_child_value(0)?
        } else {
            return None;
        };
    }
    None
}

/// Starts reading and following the preference; `report` runs on the UI
/// thread with every known value (`None` = no preference). Returns at
/// once; a missing bus or portal reports nothing.
pub(crate) fn follow(report: Rc<dyn Fn(Option<bool>)>) {
    gio::bus_get(
        gio::BusType::Session,
        None::<&gio::Cancellable>,
        move |res| {
            let Ok(conn) = res else { return };
            let r = report.clone();
            // Kept for the process lifetime (the subscription holds the
            // connection).
            let sub = conn.subscribe_to_signal(
                Some(NAME),
                Some(IFACE),
                Some("SettingChanged"),
                Some(PATH),
                Some(NAMESPACE),
                gio::DBusSignalFlags::NONE,
                move |sig: gio::DBusSignalRef<'_>| {
                    let params = sig.parameters;
                    let key = params.try_child_value(1).and_then(|k| k.get::<String>());
                    if key.as_deref() == Some(KEY)
                        && let Some(s) = params.try_child_value(2).as_ref().and_then(scheme_of)
                    {
                        r(prefers_dark(s));
                    }
                },
            );
            SUBSCRIPTION.with(|s| *s.borrow_mut() = Some(sub));
            read(&conn, "ReadOne", report);
        },
    );
}

thread_local! {
    /// The `SettingChanged` subscription, kept for the process lifetime.
    static SUBSCRIPTION: std::cell::RefCell<Option<gio::SignalSubscription>> =
        const { std::cell::RefCell::new(None) };
}

fn read(conn: &gio::DBusConnection, method: &'static str, report: Rc<dyn Fn(Option<bool>)>) {
    let c2 = conn.clone();
    conn.call(
        Some(NAME),
        PATH,
        IFACE,
        method,
        Some(&(NAMESPACE, KEY).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        2000,
        None::<&gio::Cancellable>,
        move |res| match res {
            Ok(v) => {
                if let Some(s) = scheme_of(&v) {
                    report(prefers_dark(s));
                }
            }
            Err(e) if method == "ReadOne" && e.matches(gio::DBusError::UnknownMethod) => {
                read(&c2, "Read", report);
            }
            Err(_) => {}
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_scheme_values() {
        assert_eq!(prefers_dark(0), None);
        assert_eq!(prefers_dark(1), Some(true));
        assert_eq!(prefers_dark(2), Some(false));
        assert_eq!(prefers_dark(9), None);
    }

    #[test]
    fn values_are_unwrapped() {
        // ReadOne: (v) holding u.
        let one = glib::Variant::tuple_from_iter([glib::Variant::from_variant(&1u32.to_variant())]);
        assert_eq!(scheme_of(&one), Some(1));
        // Read: (v) holding v holding u.
        let read = glib::Variant::tuple_from_iter([glib::Variant::from_variant(
            &glib::Variant::from_variant(&2u32.to_variant()),
        )]);
        assert_eq!(scheme_of(&read), Some(2));
        assert_eq!(scheme_of(&"x".to_variant()), None);
    }
}
