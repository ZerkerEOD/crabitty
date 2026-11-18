//! The session daemon's helpers (`docs/specs/remote-sessions.md` 14.4,
//! 18.3, 26.2): `secret` serves `hermitty_keychain::tool_wire` and
//! `notify-desktop` serves `hermitty_notify::desktop_helper`. Each helper
//! runs as a real child process with a cleared environment that names only
//! a private `dbus-daemon` (no service directories, so nothing is
//! activated) and a private, empty `XDG_RUNTIME_DIR`: never the user's
//! session bus, keyring or notification server. The Secret Service is the
//! keychain's fake (`fake-service`); the notification server is a small
//! fake in this file, after the Phase 3 window test's
//! (`shells/linux-gtk/src/linux/fakebus.rs`).

#![cfg(target_os = "linux")]

use std::cell::Cell;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gio::glib;
use gio::prelude::*;
use hermitty_keychain::fake::{Fake, FakeItem, PrivateBus};
use hermitty_keychain::tool_wire::{self, SecretRequest, SecretResponse, SecretStatus};
use hermitty_notify::desktop_helper::{self, DesktopRequest, DesktopResponse, DesktopStatus};

/// The tool built next to this test (`target/<profile>/`).
fn tool() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().join(format!(
        "{}{}",
        hermitty_brand::PLUGIN_TOOL_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}
const SVC: &str = "io.example.App.sessiond";

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tool-helpers-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("runtime")).unwrap();
    d
}

/// A private bus, or `None` (and a message) when `dbus-daemon` is missing.
fn bus(d: &Path) -> Option<PrivateBus> {
    match PrivateBus::start(&d.join("bus")) {
        Ok(b) => Some(b),
        Err(e) => {
            eprintln!("skipped: no private D-Bus ({e})");
            None
        }
    }
}

/// Runs `tool <cmd>` with `input` on standard input. The environment is
/// cleared: the bus is `address` (or none), the runtime directory is
/// private and empty, so the `$XDG_RUNTIME_DIR/bus` fallback finds nothing.
fn run(cmd: &str, d: &Path, address: Option<&str>, input: &[u8]) -> Output {
    let mut c = Command::new(tool());
    c.arg(cmd)
        .env_clear()
        .env("XDG_RUNTIME_DIR", d.join("runtime"))
        .env("HOME", d)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(a) = address {
        c.env("DBUS_SESSION_BUS_ADDRESS", a);
    }
    let mut child = c.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    // The helper stops reading at its cap; a broken pipe is expected then.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    let _ = writer.join();
    out
}

fn secret(d: &Path, address: Option<&str>, input: &[u8]) -> SecretResponse {
    let o = run("secret", d, address, input);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    // Nothing is logged, whatever happened.
    assert!(
        o.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    tool_wire::decode_response(&o.stdout).expect("a well-formed response")
}

fn req(r: &SecretRequest) -> Vec<u8> {
    tool_wire::encode_request(r)
}

fn get(name: &str) -> Vec<u8> {
    req(&SecretRequest::Get {
        service: SVC.into(),
        name: name.into(),
    })
}

#[test]
fn secret_gets_sets_and_deletes_in_the_secret_service() {
    let d = dir("secret-rt");
    let Some(bus) = bus(&d) else { return };
    let fake = Fake::start(&bus.address, Vec::new()).unwrap();
    let a = Some(bus.address.as_str());

    let probe = secret(&d, a, &req(&SecretRequest::Probe));
    assert_eq!(probe.status, SecretStatus::Ok, "{probe:?}");
    assert_eq!(secret(&d, a, &get("token")).status, SecretStatus::NotFound);

    let value = "s3cret-é\n".repeat(100);
    let set = secret(
        &d,
        a,
        &req(&SecretRequest::Set {
            service: SVC.into(),
            name: "token".into(),
            value: value.clone(),
        }),
    );
    assert_eq!(
        set,
        SecretResponse {
            status: SecretStatus::Ok,
            value_or_message: String::new()
        }
    );
    let items = fake.items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].value, value.as_bytes());
    assert_eq!(
        items[0].attributes.get("service").map(String::as_str),
        Some(SVC)
    );
    assert_eq!(
        items[0].attributes.get("account").map(String::as_str),
        Some("token")
    );
    assert_eq!(
        items[0].attributes.get("xdg:schema"),
        Some(&hermitty_keychain::schema())
    );

    let got = secret(&d, a, &get("token"));
    assert_eq!(got.status, SecretStatus::Ok);
    assert_eq!(got.value_or_message, value);

    // The largest value the wire allows round-trips.
    let big = "v".repeat(tool_wire::VALUE_MAX);
    let set = req(&SecretRequest::Set {
        service: SVC.into(),
        name: "big".into(),
        value: big.clone(),
    });
    assert_eq!(secret(&d, a, &set).status, SecretStatus::Ok);
    assert_eq!(secret(&d, a, &get("big")).value_or_message, big);

    let del = |name: &str| {
        req(&SecretRequest::Delete {
            service: SVC.into(),
            name: name.into(),
        })
    };
    assert_eq!(secret(&d, a, &del("token")).status, SecretStatus::Ok);
    assert_eq!(secret(&d, a, &get("token")).status, SecretStatus::NotFound);
    // Absent: not an error, as in the keychain.
    assert_eq!(secret(&d, a, &del("token")).status, SecretStatus::Ok);
    assert_eq!(fake.items().len(), 1);
    // Purge removes every entry of the service and answers the count.
    let purge = req(&SecretRequest::Purge {
        service: SVC.into(),
    });
    let r = secret(&d, a, &purge);
    assert_eq!(
        (r.status, r.value_or_message.as_str()),
        (SecretStatus::Ok, "1")
    );
    assert!(fake.items().is_empty());
    let r = secret(&d, a, &purge);
    assert_eq!(
        (r.status, r.value_or_message.as_str()),
        (SecretStatus::Ok, "0")
    );
    assert_eq!(secret(&d, a, &set).status, SecretStatus::Ok);
    // The secret travelled in a plain session on the private bus.
    assert!(fake.calls().iter().any(|c| c == "OpenSession plain"));

    // A malformed entry never reaches the bus.
    let before = fake.calls().len();
    let bad = secret(
        &d,
        a,
        &req(&SecretRequest::Get {
            service: "a/b".into(),
            name: "x".into(),
        }),
    );
    assert_eq!(bad.status, SecretStatus::Failed);
    assert_eq!(fake.calls().len(), before);
    drop(fake);
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn secret_reports_a_missing_service_as_unavailable_and_a_locked_keyring_as_locked() {
    let d = dir("secret-unavail");
    let Some(bus) = bus(&d) else { return };
    let a = Some(bus.address.as_str());
    // A bus without a Secret Service (nothing is activated on it).
    assert_eq!(
        secret(&d, a, &req(&SecretRequest::Probe)).status,
        SecretStatus::Unavailable
    );
    assert_eq!(secret(&d, a, &get("k")).status, SecretStatus::Unavailable);
    // No bus at all.
    assert_eq!(
        secret(&d, None, &req(&SecretRequest::Probe)).status,
        SecretStatus::Unavailable
    );
    assert_eq!(
        secret(&d, None, &get("k")).status,
        SecretStatus::Unavailable
    );

    // A locked item whose unlock prompt is dismissed.
    let fake = Fake::start(
        &bus.address,
        vec![FakeItem {
            path: String::new(),
            attributes: [
                ("xdg:schema".to_owned(), hermitty_keychain::schema()),
                ("service".to_owned(), SVC.to_owned()),
                ("account".to_owned(), "k".to_owned()),
            ]
            .into_iter()
            .collect(),
            value: b"hidden".to_vec(),
            locked: true,
        }],
    )
    .unwrap();
    fake.dismiss_prompts.store(true, Ordering::SeqCst);
    let r = secret(&d, a, &get("k"));
    assert_eq!(r.status, SecretStatus::Locked, "{r:?}");
    assert!(!r.value_or_message.contains("hidden"));
    // Unlocked through the keyring's prompt.
    fake.dismiss_prompts.store(false, Ordering::SeqCst);
    let r = secret(&d, a, &get("k"));
    assert_eq!(r.status, SecretStatus::Ok);
    assert_eq!(r.value_or_message, "hidden");
    drop(fake);
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn secret_refuses_hostile_requests_without_touching_the_bus() {
    let d = dir("secret-hostile");
    let Some(bus) = bus(&d) else { return };
    let fake = Fake::start(&bus.address, Vec::new()).unwrap();
    let a = Some(bus.address.as_str());
    let good = req(&SecretRequest::Set {
        service: SVC.into(),
        name: "k".into(),
        value: "v".into(),
    });
    let mut wrong_version = good.clone();
    wrong_version[3] = b'2';
    let mut trailing = good.clone();
    trailing.push(0);
    let mut over_cap = tool_wire::REQUEST_MAGIC.to_vec();
    over_cap.push(2);
    over_cap.extend_from_slice(&(tool_wire::NAME_MAX as u32 + 1).to_le_bytes());
    over_cap.extend(std::iter::repeat_n(b'a', tool_wire::NAME_MAX + 1));
    // Longer than any well-formed request: refused after the cap, not
    // read to the end.
    let mut oversize = req(&SecretRequest::Set {
        service: SVC.into(),
        name: "k".into(),
        value: "v".repeat(tool_wire::VALUE_MAX),
    });
    oversize.extend(std::iter::repeat_n(0u8, 8 << 20));
    let value_over_cap = req(&SecretRequest::Set {
        service: SVC.into(),
        name: "k".into(),
        value: "v".repeat(tool_wire::VALUE_MAX + 1),
    });
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("truncated", good[..good.len() - 1].to_vec()),
        ("magic only", good[..4].to_vec()),
        ("wrong version", wrong_version),
        ("trailing", trailing),
        ("name over cap", over_cap),
        ("value over cap", value_over_cap),
        ("oversize", oversize),
        ("not utf-8", {
            let mut b = tool_wire::REQUEST_MAGIC.to_vec();
            b.extend_from_slice(&[1, 1, 0, 0, 0, 0xff, 0, 0, 0, 0]);
            b
        }),
        ("unknown op", {
            let mut b = good.clone();
            b[4] = 9;
            b
        }),
    ];
    for (what, input) in cases {
        let r = secret(&d, a, &input);
        assert_eq!(r.status, SecretStatus::Failed, "{what}: {r:?}");
        assert!(
            r.value_or_message.starts_with("bad request"),
            "{what}: {r:?}"
        );
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert!(fake.items().is_empty());
    // Arguments are a usage error.
    let o = Command::new(tool())
        .args(["secret", "extra"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
    drop(fake);
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}

// ------------------------------------------------------------ notifications

const NOTIFY_XML: &str = r#"<node>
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
  </interface>
</node>"#;

/// One `Notify` call as the fake server saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    app: String,
    replaces: u32,
    icon: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    desktop_entry: Option<String>,
    urgency: Option<u8>,
    timeout: i32,
}

/// A fake notification server (a thread with its own main context),
/// stopped on drop.
struct FakeNotifications {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    shown: Arc<Mutex<Vec<Shown>>>,
}

impl FakeNotifications {
    fn start(address: &str, markup: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let (s, sh, address) = (stop.clone(), shown.clone(), address.to_owned());
        let thread = std::thread::spawn(move || {
            let ctx = glib::MainContext::new();
            let _ = ctx.with_thread_default(|| {
                let conn = gio::DBusConnection::for_address_sync(
                    &address,
                    gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                        | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                    None,
                    None::<&gio::Cancellable>,
                )
                .unwrap();
                let node = gio::DBusNodeInfo::for_xml(NOTIFY_XML).unwrap();
                let iface = node
                    .lookup_interface("org.freedesktop.Notifications")
                    .unwrap();
                let next = Rc::new(Cell::new(1u32));
                let _reg = conn
                    .register_object("/org/freedesktop/Notifications", &iface)
                    .method_call(move |_c, _s, _p, _i, method, params, inv| match method {
                        "GetCapabilities" => {
                            let mut caps = vec!["body".to_owned()];
                            if markup {
                                caps.push("body-markup".into());
                            }
                            inv.return_value(Some(&(caps,).to_variant()));
                        }
                        "GetServerInformation" => {
                            inv.return_value(Some(&("fake", "test", "0", "1.2").to_variant()));
                        }
                        "Notify" => {
                            let hints = glib::VariantDict::new(Some(&params.child_value(6)));
                            sh.lock().unwrap().push(Shown {
                                app: params.child_value(0).get().unwrap_or_default(),
                                replaces: params.child_value(1).get().unwrap_or(9),
                                icon: params.child_value(2).get().unwrap_or_default(),
                                summary: params.child_value(3).get().unwrap_or_default(),
                                body: params.child_value(4).get().unwrap_or_default(),
                                actions: params.child_value(5).get().unwrap_or_default(),
                                desktop_entry: hints.lookup("desktop-entry").ok().flatten(),
                                urgency: hints.lookup("urgency").ok().flatten(),
                                timeout: params.child_value(7).get().unwrap_or(0),
                            });
                            let id = next.get();
                            next.set(id + 1);
                            inv.return_value(Some(&(id,).to_variant()));
                        }
                        _ => inv
                            .return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", method),
                    })
                    .build()
                    .unwrap();
                // Queue for the name rather than give up when it is taken:
                // the previous fake's owner may still hold it until the bus
                // has processed that connection's close. Ready only once the
                // bus names this connection as the owner.
                let name = "org.freedesktop.Notifications";
                conn.call_sync(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "RequestName",
                    Some(&(name, 0u32).to_variant()),
                    Some(glib::VariantTy::new("(u)").unwrap()),
                    gio::DBusCallFlags::NONE,
                    2000,
                    None::<&gio::Cancellable>,
                )
                .unwrap();
                let me = conn.unique_name().map(|n| n.to_string());
                let owned = Instant::now() + Duration::from_secs(10);
                loop {
                    let owner = conn
                        .call_sync(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "GetNameOwner",
                            Some(&(name,).to_variant()),
                            Some(glib::VariantTy::new("(s)").unwrap()),
                            gio::DBusCallFlags::NONE,
                            2000,
                            None::<&gio::Cancellable>,
                        )
                        .ok()
                        .and_then(|v| v.child_value(0).get::<String>());
                    if owner.is_some() && owner == me {
                        break;
                    }
                    assert!(
                        Instant::now() < owned,
                        "the fake notification server never owned its name (owner {owner:?})"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                tx.send(()).unwrap();
                let end = Instant::now() + Duration::from_secs(300);
                while !s.load(Ordering::SeqCst) && Instant::now() < end {
                    if !ctx.iteration(false) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                let _ = conn.close_sync(None::<&gio::Cancellable>);
            });
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the fake notification server started");
        Self {
            stop,
            thread: Some(thread),
            shown,
        }
    }

    fn shown(&self) -> Vec<Shown> {
        self.shown.lock().unwrap().clone()
    }
}

impl Drop for FakeNotifications {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn notify(d: &Path, address: Option<&str>, input: &[u8]) -> DesktopResponse {
    let o = run("notify-desktop", d, address, input);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        o.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    desktop_helper::decode_response(&o.stdout).expect("a well-formed response")
}

fn note(title: &str, body: &str, urgency: u8) -> Vec<u8> {
    desktop_helper::encode_request(&DesktopRequest {
        title: title.into(),
        body: body.into(),
        urgency,
    })
}

#[test]
fn notify_desktop_calls_the_freedesktop_notify_method() {
    let d = dir("notify");
    let Some(bus) = bus(&d) else { return };
    let a = Some(bus.address.as_str());
    let server = FakeNotifications::start(&bus.address, true);

    let r = notify(&d, a, &note("Build done", "exit 0 <b>&</b>", 2));
    assert_eq!(r.status, DesktopStatus::Shown, "{r:?}");
    let r = notify(&d, a, &note("t\u{1b}]2;x\u{7}", "line\nnext\u{7}", 0));
    assert_eq!(r.status, DesktopStatus::Shown, "{r:?}");
    let shown = server.shown();
    assert_eq!(shown.len(), 2);
    assert_eq!(
        shown[0],
        Shown {
            app: hermitty_brand::PRODUCT_NAME.into(),
            replaces: 0,
            icon: hermitty_brand::APP_ID.into(),
            summary: "Build done".into(),
            // The server takes markup: the body is escaped.
            body: "exit 0 &lt;b&gt;&amp;&lt;/b&gt;".into(),
            actions: Vec::new(),
            desktop_entry: Some(hermitty_brand::APP_ID.into()),
            urgency: Some(2),
            timeout: -1,
        }
    );
    // Control characters from panes never reach the server.
    assert_eq!(shown[1].summary, "t ]2;x ");
    assert_eq!(shown[1].body, "line\nnext ");
    assert_eq!(shown[1].urgency, Some(0));
    drop(server);

    // A server without body markup gets the body as it is.
    let server = FakeNotifications::start(&bus.address, false);
    assert_eq!(
        notify(&d, a, &note("T", "<i>", 1)).status,
        DesktopStatus::Shown
    );
    assert_eq!(server.shown()[0].body, "<i>");
    assert_eq!(server.shown()[0].urgency, Some(1));
    drop(server);
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn notify_desktop_without_a_service_or_bus_says_so() {
    let d = dir("notify-none");
    let Some(bus) = bus(&d) else { return };
    let r = notify(&d, Some(&bus.address), &note("T", "b", 1));
    assert_eq!(r.status, DesktopStatus::NoService, "{r:?}");
    let r = notify(&d, None, &note("T", "b", 1));
    assert_eq!(r.status, DesktopStatus::NoService, "{r:?}");
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn notify_desktop_refuses_hostile_requests() {
    let d = dir("notify-hostile");
    let Some(bus) = bus(&d) else { return };
    let a = Some(bus.address.as_str());
    let server = FakeNotifications::start(&bus.address, true);
    let good = note("T", "b", 1);
    let mut wrong_version = good.clone();
    wrong_version[3] = b'2';
    let mut trailing = good.clone();
    trailing.push(0);
    let mut urgency = good.clone();
    *urgency.last_mut().unwrap() = 3;
    let mut oversize = note(
        &"t".repeat(desktop_helper::TITLE_MAX),
        &"b".repeat(desktop_helper::BODY_MAX),
        1,
    );
    oversize.extend(std::iter::repeat_n(0u8, 1 << 20));
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("truncated", good[..good.len() - 1].to_vec()),
        ("wrong version", wrong_version),
        ("trailing", trailing),
        ("urgency", urgency),
        (
            "title over cap",
            note(&"t".repeat(desktop_helper::TITLE_MAX + 1), "", 1),
        ),
        (
            "body over cap",
            note("t", &"b".repeat(desktop_helper::BODY_MAX + 1), 1),
        ),
        ("oversize", oversize),
    ];
    for (what, input) in cases {
        let r = notify(&d, a, &input);
        assert_eq!(r.status, DesktopStatus::Failed, "{what}: {r:?}");
        assert!(r.message.starts_with("bad request"), "{what}: {r:?}");
    }
    assert!(server.shown().is_empty());
    // The largest well-formed request is shown.
    let max = note(
        &"t".repeat(desktop_helper::TITLE_MAX),
        &"b".repeat(desktop_helper::BODY_MAX),
        1,
    );
    assert_eq!(notify(&d, a, &max).status, DesktopStatus::Shown);
    assert_eq!(server.shown().len(), 1);
    let o = Command::new(tool())
        .args(["notify-desktop", "extra"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    drop(server);
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}
