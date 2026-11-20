//! Test support, not product behaviour (feature `fake-service`): a private
//! session bus (`dbus-daemon` with no service directories, so nothing is
//! activated) and a small in-memory Secret Service on it, so the keychain
//! is tested without the user's session bus or keyring.
//!
//! The fake implements what [`crate::secret_service`] calls:
//! `OpenSession` (`plain` only), `SearchItems`, `Unlock` with a prompt
//! for locked items (`Prompt.Prompt` emits `Completed`; dismissed when
//! [`Fake::dismiss_prompts`] is set), `ReadAlias("default")`,
//! `Collection.CreateItem` (replace by attributes), `Item.GetSecret`,
//! `Item.Delete`. Every call is logged ([`Fake::calls`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gio::glib;
use gio::prelude::*;
use glib::variant::ObjectPath;

/// A private session bus, stopped on drop.
#[derive(Debug)]
pub struct PrivateBus {
    daemon: Child,
    /// Its address.
    pub address: String,
    dir: PathBuf,
}

impl PrivateBus {
    /// Starts `dbus-daemon` with a socket in `dir` (created).
    pub fn start(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let socket = dir.join("bus");
        let listen = if socket.as_os_str().len() < 100 {
            format!("unix:path={}", socket.display())
        } else {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            format!("unix:abstract=keychain-bus-{}-{nanos}", std::process::id())
        };
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{listen}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
            ),
        )
        .map_err(|e| e.to_string())?;
        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("dbus-daemon: {e}"))?;
        let mut out = daemon.stdout.take().ok_or("no stdout")?;
        let mut buf = [0u8; 512];
        let mut address = String::new();
        let start = Instant::now();
        while !address.contains('\n') && start.elapsed() < Duration::from_secs(5) {
            let n = out.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            address.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        let address = address.trim().to_owned();
        if !address.starts_with("unix:") {
            let _ = daemon.kill();
            return Err(format!("bus address {address:?}"));
        }
        Ok(Self {
            daemon,
            address,
            dir: dir.to_path_buf(),
        })
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_file(self.dir.join("bus"));
    }
}

/// One stored item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FakeItem {
    /// Object path.
    pub path: String,
    /// Attributes.
    pub attributes: HashMap<String, String>,
    /// The secret.
    pub value: Vec<u8>,
    /// Locked (needs `Unlock`).
    pub locked: bool,
}

#[derive(Debug, Default)]
struct Store {
    items: Vec<FakeItem>,
    next: u32,
    prompts: HashMap<String, Vec<String>>,
}

/// A running fake Secret Service, stopped on drop.
#[derive(Debug)]
pub struct Fake {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    items: Arc<Mutex<Vec<FakeItem>>>,
    calls: Arc<Mutex<Vec<String>>>,
    /// Prompts are dismissed instead of unlocking.
    pub dismiss_prompts: Arc<AtomicBool>,
}

const XML: &str = r#"<node>
  <interface name="org.freedesktop.Secret.Service">
    <method name="OpenSession">
      <arg type="s" direction="in"/><arg type="v" direction="in"/>
      <arg type="v" direction="out"/><arg type="o" direction="out"/>
    </method>
    <method name="SearchItems">
      <arg type="a{ss}" direction="in"/>
      <arg type="ao" direction="out"/><arg type="ao" direction="out"/>
    </method>
    <method name="Unlock">
      <arg type="ao" direction="in"/>
      <arg type="ao" direction="out"/><arg type="o" direction="out"/>
    </method>
    <method name="ReadAlias">
      <arg type="s" direction="in"/><arg type="o" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.Secret.Collection">
    <method name="CreateItem">
      <arg type="a{sv}" direction="in"/><arg type="(oayays)" direction="in"/>
      <arg type="b" direction="in"/>
      <arg type="o" direction="out"/><arg type="o" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.Secret.Item">
    <method name="GetSecret">
      <arg type="o" direction="in"/><arg type="(oayays)" direction="out"/>
    </method>
    <method name="Delete"><arg type="o" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.Secret.Prompt">
    <method name="Prompt"><arg type="s" direction="in"/></method>
    <method name="Dismiss"/>
    <signal name="Completed"><arg type="b"/><arg type="v"/></signal>
  </interface>
</node>"#;

const COLLECTION: &str = "/org/freedesktop/secrets/collection/login";

type RegisterItem = dyn Fn(&gio::DBusConnection, &str);

fn op(p: &str) -> ObjectPath {
    ObjectPath::try_from(p.to_owned()).expect("object path")
}

impl Fake {
    /// Starts the fake on the bus at `address` with `preload` items
    /// (their paths are assigned), and waits until it owns its name.
    pub fn start(address: &str, preload: Vec<FakeItem>) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let items = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dismiss = Arc::new(AtomicBool::new(false));
        let preload = Arc::new(Mutex::new(preload));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let address = address.to_owned();
        let (s, i, c, d, p) = (
            stop.clone(),
            items.clone(),
            calls.clone(),
            dismiss.clone(),
            preload.clone(),
        );
        let thread = std::thread::spawn(move || {
            let ctx = glib::MainContext::new();
            let _ = ctx.with_thread_default(|| {
                let r = serve(&address, &s, &i, &c, &d, &p, &ctx, &ready_tx);
                if let Err(e) = r {
                    let _ = ready_tx.send(Err(e));
                }
            });
        });
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                thread: Some(thread),
                items,
                calls,
                dismiss_prompts: dismiss,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the fake Secret Service did not start".into()),
        }
    }

    /// The stored items now.
    pub fn items(&self) -> Vec<FakeItem> {
        self.items.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Every call so far (`Method arg...`).
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    address: &str,
    stop: &Arc<AtomicBool>,
    mirror: &Arc<Mutex<Vec<FakeItem>>>,
    calls: &Arc<Mutex<Vec<String>>>,
    dismiss: &Arc<AtomicBool>,
    preload: &Arc<Mutex<Vec<FakeItem>>>,
    ctx: &glib::MainContext,
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let conn = gio::DBusConnection::for_address_sync(
        address,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        None::<&gio::Cancellable>,
    )
    .map_err(|e| e.to_string())?;
    let node = gio::DBusNodeInfo::for_xml(XML).map_err(|e| e.to_string())?;
    let iface = |n: &str| node.lookup_interface(n).ok_or("no interface");
    let service = iface("org.freedesktop.Secret.Service")?;
    let collection = iface("org.freedesktop.Secret.Collection")?;
    let item_iface = iface("org.freedesktop.Secret.Item")?;
    let prompt_iface = iface("org.freedesktop.Secret.Prompt")?;
    let store = Rc::new(RefCell::new(Store::default()));
    let log = {
        let calls = calls.clone();
        move |s: String| calls.lock().unwrap_or_else(|e| e.into_inner()).push(s)
    };
    let sync = {
        let store = store.clone();
        let mirror = mirror.clone();
        move || {
            *mirror.lock().unwrap_or_else(|e| e.into_inner()) = store.borrow().items.clone();
        }
    };

    // Items are objects: registered when created (or preloaded).
    let register_item: Rc<RegisterItem> = {
        let store = store.clone();
        let item_iface = item_iface.clone();
        let log = log.clone();
        let sync = sync.clone();
        Rc::new(move |conn: &gio::DBusConnection, path: &str| {
            let store = store.clone();
            let log = log.clone();
            let sync = sync.clone();
            let _ = conn
                .register_object(path, &item_iface)
                .method_call(move |_c, _s, path, _i, method, _params, inv| {
                    log(format!("{method} {path}"));
                    let mut st = store.borrow_mut();
                    let Some(pos) = st.items.iter().position(|i| i.path == path) else {
                        inv.return_dbus_error("org.freedesktop.DBus.Error.UnknownObject", "gone");
                        return;
                    };
                    match method {
                        "GetSecret" => {
                            if st.items[pos].locked {
                                inv.return_dbus_error(
                                    "org.freedesktop.Secret.Error.IsLocked",
                                    "locked",
                                );
                                return;
                            }
                            let v = (
                                op("/org/freedesktop/secrets/session/1"),
                                Vec::<u8>::new(),
                                st.items[pos].value.clone(),
                                "text/plain".to_owned(),
                            );
                            inv.return_value(Some(&(v,).to_variant()));
                        }
                        "Delete" => {
                            st.items.remove(pos);
                            drop(st);
                            sync();
                            inv.return_value(Some(&(op("/"),).to_variant()));
                        }
                        _ => inv.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", "?"),
                    }
                })
                .build();
        })
    };

    for mut it in preload.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        let mut st = store.borrow_mut();
        st.next += 1;
        it.path = format!("{COLLECTION}/{}", st.next);
        let p = it.path.clone();
        st.items.push(it);
        drop(st);
        register_item(&conn, &p);
    }
    sync();

    {
        let store = store.clone();
        let log = log.clone();
        let dismiss = dismiss.clone();
        let prompt_iface = prompt_iface.clone();
        let sync = sync.clone();
        conn.register_object("/org/freedesktop/secrets", &service)
            .method_call(move |conn, _s, _p, _i, method, params, inv| match method {
                "OpenSession" => {
                    let alg = params.child_value(0).get::<String>().unwrap_or_default();
                    log(format!("OpenSession {alg}"));
                    if alg != "plain" {
                        inv.return_dbus_error(
                            "org.freedesktop.DBus.Error.NotSupported",
                            "plain only",
                        );
                        return;
                    }
                    // As GNOME Keyring does: the input of `plain` is a
                    // string in one variant, nothing else.
                    let input = params.child_value(1).as_variant();
                    if !input.is_some_and(|v| v.is::<String>()) {
                        log("OpenSession input refused".to_owned());
                        inv.return_dbus_error(
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            "The session algorithm input argument (plain) was invalid",
                        );
                        return;
                    }
                    let out = ("".to_variant(), op("/org/freedesktop/secrets/session/1"));
                    inv.return_value(Some(&out.to_variant()));
                }
                "SearchItems" => {
                    let attrs = params
                        .child_value(0)
                        .get::<HashMap<String, String>>()
                        .unwrap_or_default();
                    let mut keys: Vec<_> = attrs.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    keys.sort();
                    log(format!("SearchItems {}", keys.join(" ")));
                    let st = store.borrow();
                    let matching = st
                        .items
                        .iter()
                        .filter(|i| attrs.iter().all(|(k, v)| i.attributes.get(k) == Some(v)));
                    let (mut un, mut lo) = (Vec::new(), Vec::new());
                    for i in matching {
                        if i.locked {
                            lo.push(op(&i.path));
                        } else {
                            un.push(op(&i.path));
                        }
                    }
                    inv.return_value(Some(&(un, lo).to_variant()));
                }
                "Unlock" => {
                    let objs = params
                        .child_value(0)
                        .get::<Vec<ObjectPath>>()
                        .unwrap_or_default();
                    let objs: Vec<String> = objs.iter().map(|p| p.as_str().to_owned()).collect();
                    log(format!("Unlock {}", objs.join(" ")));
                    let mut st = store.borrow_mut();
                    let locked: Vec<String> = objs
                        .iter()
                        .filter(|p| st.items.iter().any(|i| &i.path == *p && i.locked))
                        .cloned()
                        .collect();
                    let done: Vec<ObjectPath> = objs
                        .iter()
                        .filter(|p| !locked.contains(p))
                        .map(|p| op(p))
                        .collect();
                    if locked.is_empty() {
                        inv.return_value(Some(&(done, op("/")).to_variant()));
                        return;
                    }
                    st.next += 1;
                    let prompt = format!("/org/freedesktop/secrets/prompt/{}", st.next);
                    st.prompts.insert(prompt.clone(), locked);
                    drop(st);
                    let store = store.clone();
                    let log = log.clone();
                    let dismiss = dismiss.clone();
                    let sync = sync.clone();
                    let _ = conn
                        .register_object(&prompt, &prompt_iface)
                        .method_call(move |conn, _s, path, _i, method, _params, inv| {
                            log(format!("{method} {path}"));
                            inv.return_value(None);
                            let objs = store.borrow_mut().prompts.remove(path).unwrap_or_default();
                            let dismissed = method == "Dismiss" || dismiss.load(Ordering::SeqCst);
                            if !dismissed {
                                for i in store.borrow_mut().items.iter_mut() {
                                    if objs.contains(&i.path) {
                                        i.locked = false;
                                    }
                                }
                                sync();
                            }
                            let list: Vec<ObjectPath> = if dismissed {
                                Vec::new()
                            } else {
                                objs.iter().map(|p| op(p)).collect()
                            };
                            let _ = conn.emit_signal(
                                None,
                                path,
                                "org.freedesktop.Secret.Prompt",
                                "Completed",
                                Some(&(dismissed, list.to_variant()).to_variant()),
                            );
                        })
                        .build();
                    inv.return_value(Some(&(done, op(&prompt)).to_variant()));
                }
                "ReadAlias" => {
                    let name = params.child_value(0).get::<String>().unwrap_or_default();
                    log(format!("ReadAlias {name}"));
                    let p = if name == "default" { COLLECTION } else { "/" };
                    inv.return_value(Some(&(op(p),).to_variant()));
                }
                _ => inv.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", "?"),
            })
            .build()
            .map_err(|e| e.to_string())?;
    }
    {
        let store = store.clone();
        let log = log.clone();
        let register_item = register_item.clone();
        let sync = sync.clone();
        conn.register_object(COLLECTION, &collection)
            .method_call(move |conn, _s, _p, _i, method, params, inv| {
                if method != "CreateItem" {
                    inv.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", "?");
                    return;
                }
                let props = params.child_value(0);
                let dict = glib::VariantDict::new(Some(&props));
                let attrs = dict
                    .lookup::<HashMap<String, String>>("org.freedesktop.Secret.Item.Attributes")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let secret = params
                    .child_value(1)
                    .get::<(ObjectPath, Vec<u8>, Vec<u8>, String)>();
                let replace = params.child_value(2).get::<bool>().unwrap_or(false);
                let Some((_, _, value, _)) = secret else {
                    inv.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", "secret");
                    return;
                };
                let mut keys: Vec<_> = attrs.iter().map(|(k, v)| format!("{k}={v}")).collect();
                keys.sort();
                log(format!("CreateItem {}", keys.join(" ")));
                let mut st = store.borrow_mut();
                if replace && let Some(i) = st.items.iter_mut().find(|i| i.attributes == attrs) {
                    i.value = value;
                    let p = i.path.clone();
                    drop(st);
                    sync();
                    inv.return_value(Some(&(op(&p), op("/")).to_variant()));
                    return;
                }
                st.next += 1;
                let path = format!("{COLLECTION}/{}", st.next);
                st.items.push(FakeItem {
                    path: path.clone(),
                    attributes: attrs,
                    value,
                    locked: false,
                });
                drop(st);
                register_item(&conn, &path);
                sync();
                inv.return_value(Some(&(op(&path), op("/")).to_variant()));
            })
            .build()
            .map_err(|e| e.to_string())?;
    }
    conn.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "RequestName",
        Some(&("org.freedesktop.secrets", 4u32).to_variant()),
        Some(glib::VariantTy::new("(u)").expect("type")),
        gio::DBusCallFlags::NONE,
        2000,
        None::<&gio::Cancellable>,
    )
    .map_err(|e| e.to_string())?;
    let _ = ready.send(Ok(()));
    let end = Instant::now() + Duration::from_secs(600);
    while !stop.load(Ordering::SeqCst) && Instant::now() < end {
        if !ctx.iteration(false) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let _ = conn.close_sync(None::<&gio::Cancellable>);
    Ok(())
}
