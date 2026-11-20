//! The freedesktop.org Secret Service (API 0.2,
//! specifications.freedesktop.org/secret-service-spec/latest/, read
//! 2026-11-16) through GIO's D-Bus client.
//!
//! Calls used: `Service.OpenSession("plain")`, `Service.SearchItems`,
//! `Service.Unlock` (and `Prompt.Prompt` with its `Completed` signal when
//! the keyring asks the user), `Service.ReadAlias("default")`,
//! `Collection.CreateItem` (replace), `Item.GetSecret`, `Item.Delete`.
//! Every call is synchronous on the caller's thread (a plugin worker in
//! the GUI, the tool's main thread); only a prompt iterates a private
//! main context on that thread while it waits for the user.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gio::glib;
use gio::prelude::*;
use glib::variant::ObjectPath;

use crate::{Keychain, KeychainError, check, schema};

const BUS_NAME: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SERVICE: &str = "org.freedesktop.Secret.Service";
const COLLECTION: &str = "org.freedesktop.Secret.Collection";
const ITEM: &str = "org.freedesktop.Secret.Item";
const PROMPT: &str = "org.freedesktop.Secret.Prompt";
/// D-Bus call timeout.
const CALL_MS: i32 = 10_000;
/// Longest wait for the user at the keyring's unlock prompt.
pub const PROMPT_WAIT: Duration = Duration::from_secs(120);

/// The Secret Service on a D-Bus connection made at the first call.
#[derive(Debug)]
pub struct SecretService {
    address: Option<String>,
    conn: Mutex<Option<Conn>>,
}

#[derive(Debug, Clone)]
struct Conn {
    bus: gio::DBusConnection,
    session: String,
}

fn unavailable() -> KeychainError {
    KeychainError::Unavailable(
        "the Secret Service is not running in this session (a keyring such as GNOME Keyring \
         or KWallet provides it)"
            .into(),
    )
}

fn unavailable_bus() -> KeychainError {
    KeychainError::Unavailable("there is no session bus".into())
}

/// The session bus's address: `DBUS_SESSION_BUS_ADDRESS`, else the
/// systemd-style `$XDG_RUNTIME_DIR/bus`. Never autolaunched (no process is
/// started to find a keychain).
pub fn session_address() -> Option<String> {
    if let Some(a) = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .filter(|a| !a.is_empty())
    {
        return Some(a);
    }
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty())?;
    let bus = std::path::Path::new(&dir).join("bus");
    bus.exists().then(|| format!("unix:path={}", bus.display()))
}

fn failed(e: &glib::Error) -> KeychainError {
    if e.matches(gio::DBusError::ServiceUnknown)
        || e.matches(gio::DBusError::NameHasNoOwner)
        || e.matches(gio::DBusError::UnknownObject)
    {
        return unavailable();
    }
    KeychainError::Failed(e.message().to_owned())
}

fn path(p: &str) -> Result<ObjectPath, KeychainError> {
    ObjectPath::try_from(p.to_owned()).map_err(|_| KeychainError::Failed("bad object path".into()))
}

impl SecretService {
    /// The user's session bus ([`session_address`]).
    pub fn session() -> Self {
        Self {
            address: None,
            conn: Mutex::new(None),
        }
    }

    /// The bus at `address` (tests: a private bus).
    pub fn at(address: &str) -> Self {
        Self {
            address: Some(address.to_owned()),
            conn: Mutex::new(None),
        }
    }

    fn conn(&self) -> Result<Conn, KeychainError> {
        let mut g = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.as_ref()
            && !c.bus.is_closed()
        {
            return Ok(c.clone());
        }
        let bus = match &self.address {
            Some(a) => gio::DBusConnection::for_address_sync(
                a,
                gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                    | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                None,
                None::<&gio::Cancellable>,
            ),
            None => {
                let addr = session_address().ok_or_else(unavailable_bus)?;
                gio::DBusConnection::for_address_sync(
                    &addr,
                    gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                        | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                    None,
                    None::<&gio::Cancellable>,
                )
            }
        }
        .map_err(|e| KeychainError::Unavailable(format!("no session bus ({})", e.message())))?;
        let reply = bus
            .call_sync(
                Some(BUS_NAME),
                SERVICE_PATH,
                SERVICE,
                "OpenSession",
                // `(sv)`: the tuple wraps its second member in the variant
                // once. Wrapping it here as well sends a variant inside a
                // variant, which GNOME Keyring refuses.
                Some(&("plain", "".to_variant()).to_variant()),
                Some(glib::VariantTy::new("(vo)").expect("type")),
                gio::DBusCallFlags::NONE,
                CALL_MS,
                None::<&gio::Cancellable>,
            )
            .map_err(|e| failed(&e))?;
        let session = reply
            .child_value(1)
            .get::<ObjectPath>()
            .ok_or_else(|| KeychainError::Failed("OpenSession returned no session".into()))?;
        let c = Conn {
            bus,
            session: session.as_str().to_owned(),
        };
        *g = Some(c.clone());
        Ok(c)
    }

    fn call(
        c: &Conn,
        path: &str,
        iface: &str,
        method: &str,
        args: Option<glib::Variant>,
        reply: &str,
    ) -> Result<glib::Variant, KeychainError> {
        c.bus
            .call_sync(
                Some(BUS_NAME),
                path,
                iface,
                method,
                args.as_ref(),
                Some(glib::VariantTy::new(reply).expect("type")),
                gio::DBusCallFlags::NONE,
                CALL_MS,
                None::<&gio::Cancellable>,
            )
            .map_err(|e| failed(&e))
    }

    fn attributes(service: &str, name: Option<&str>) -> HashMap<String, String> {
        let mut a = HashMap::new();
        a.insert("xdg:schema".to_owned(), schema());
        a.insert("service".to_owned(), service.to_owned());
        if let Some(n) = name {
            a.insert("account".to_owned(), n.to_owned());
        }
        a
    }

    /// Items matching the attributes, unlocked (asking the user through
    /// the keyring's prompt when some are locked).
    fn search(
        &self,
        c: &Conn,
        attrs: HashMap<String, String>,
    ) -> Result<Vec<String>, KeychainError> {
        let r = Self::call(
            c,
            SERVICE_PATH,
            SERVICE,
            "SearchItems",
            Some((attrs,).to_variant()),
            "(aoao)",
        )?;
        let (unlocked, locked) = r
            .get::<(Vec<ObjectPath>, Vec<ObjectPath>)>()
            .ok_or_else(|| KeychainError::Failed("SearchItems: unexpected reply".into()))?;
        let mut out: Vec<String> = unlocked.iter().map(|p| p.as_str().to_owned()).collect();
        if !locked.is_empty() {
            let paths: Vec<String> = locked.iter().map(|p| p.as_str().to_owned()).collect();
            out.extend(self.unlock(c, &paths)?);
        }
        Ok(out)
    }

    /// Unlocks objects; returns the ones unlocked.
    fn unlock(&self, c: &Conn, objects: &[String]) -> Result<Vec<String>, KeychainError> {
        let list: Vec<ObjectPath> = objects.iter().map(|p| path(p)).collect::<Result<_, _>>()?;
        let r = Self::call(
            c,
            SERVICE_PATH,
            SERVICE,
            "Unlock",
            Some((list,).to_variant()),
            "(aoo)",
        )?;
        let (done, prompt) = r
            .get::<(Vec<ObjectPath>, ObjectPath)>()
            .ok_or_else(|| KeychainError::Failed("Unlock: unexpected reply".into()))?;
        let mut out: Vec<String> = done.iter().map(|p| p.as_str().to_owned()).collect();
        if prompt.as_str() != "/" {
            let result = Self::prompt(c, prompt.as_str())?;
            if let Some(more) = result.get::<Vec<ObjectPath>>() {
                out.extend(more.iter().map(|p| p.as_str().to_owned()));
            }
        }
        Ok(out)
    }

    /// Runs a keyring prompt and waits (at most [`PROMPT_WAIT`]) for its
    /// `Completed` signal; returns the signal's result value.
    fn prompt(c: &Conn, prompt: &str) -> Result<glib::Variant, KeychainError> {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let outcome: std::rc::Rc<std::cell::RefCell<Option<(bool, glib::Variant)>>> =
                std::rc::Rc::default();
            let o = outcome.clone();
            let _sub = c.bus.subscribe_to_signal(
                Some(BUS_NAME),
                Some(PROMPT),
                Some("Completed"),
                Some(prompt),
                None,
                gio::DBusSignalFlags::NONE,
                move |sig| {
                    let dismissed = sig.parameters.child_value(0).get::<bool>().unwrap_or(true);
                    let result = sig
                        .parameters
                        .child_value(1)
                        .as_variant()
                        .unwrap_or_else(|| ().to_variant());
                    *o.borrow_mut() = Some((dismissed, result));
                },
            );
            Self::call(c, prompt, PROMPT, "Prompt", Some(("",).to_variant()), "()")?;
            let end = Instant::now() + PROMPT_WAIT;
            while outcome.borrow().is_none() {
                if Instant::now() > end {
                    let _ = Self::call(c, prompt, PROMPT, "Dismiss", None, "()");
                    return Err(KeychainError::Cancelled);
                }
                if !ctx.iteration(false) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            match outcome.borrow_mut().take() {
                Some((false, v)) => Ok(v),
                _ => Err(KeychainError::Cancelled),
            }
        })
        .map_err(|e| KeychainError::Failed(e.to_string()))?
    }

    fn default_collection(&self, c: &Conn) -> Result<String, KeychainError> {
        let r = Self::call(
            c,
            SERVICE_PATH,
            SERVICE,
            "ReadAlias",
            Some(("default",).to_variant()),
            "(o)",
        )?;
        let p = r
            .child_value(0)
            .get::<ObjectPath>()
            .ok_or_else(|| KeychainError::Failed("ReadAlias: unexpected reply".into()))?;
        if p.as_str() == "/" {
            return Err(KeychainError::Unavailable(
                "the keyring has no default collection".into(),
            ));
        }
        Ok(p.as_str().to_owned())
    }

    fn delete_items(c: &Conn, items: &[String]) -> Result<usize, KeychainError> {
        let mut n = 0;
        for item in items {
            let r = Self::call(c, item, ITEM, "Delete", None, "(o)")?;
            let prompt = r.child_value(0).get::<ObjectPath>();
            if let Some(p) = prompt
                && p.as_str() != "/"
            {
                Self::prompt(c, p.as_str())?;
            }
            n += 1;
        }
        Ok(n)
    }
}

impl Keychain for SecretService {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        check(service, Some(name))?;
        let c = self.conn()?;
        let items = self.search(&c, Self::attributes(service, Some(name)))?;
        let Some(item) = items.first() else {
            return Ok(None);
        };
        let session = path(&c.session)?;
        let r = Self::call(
            &c,
            item,
            ITEM,
            "GetSecret",
            Some((session,).to_variant()),
            "((oayays))",
        )?;
        let ((_, _, value, _),) = r
            .get::<((ObjectPath, Vec<u8>, Vec<u8>, String),)>()
            .ok_or_else(|| KeychainError::Failed("GetSecret: unexpected reply".into()))?;
        String::from_utf8(value)
            .map(Some)
            .map_err(|_| KeychainError::Failed("the stored value is not text".into()))
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        let c = self.conn()?;
        let collection = self.default_collection(&c)?;
        // A locked collection is unlocked through the keyring's prompt.
        self.unlock(&c, std::slice::from_ref(&collection))?;
        let mut props: HashMap<String, glib::Variant> = HashMap::new();
        props.insert(
            "org.freedesktop.Secret.Item.Label".into(),
            format!("{service}: {name}").to_variant(),
        );
        props.insert(
            "org.freedesktop.Secret.Item.Attributes".into(),
            Self::attributes(service, Some(name)).to_variant(),
        );
        let secret = (
            path(&c.session)?,
            Vec::<u8>::new(),
            value.as_bytes().to_vec(),
            "text/plain".to_owned(),
        );
        let r = Self::call(
            &c,
            &collection,
            COLLECTION,
            "CreateItem",
            Some((props, secret, true).to_variant()),
            "(oo)",
        )?;
        let prompt = r.child_value(1).get::<ObjectPath>();
        if let Some(p) = prompt
            && p.as_str() != "/"
        {
            Self::prompt(&c, p.as_str())?;
        }
        Ok(())
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        let c = self.conn()?;
        let items = self.search(&c, Self::attributes(service, Some(name)))?;
        Self::delete_items(&c, &items).map(|_| ())
    }

    fn purge(&self, service: &str) -> Result<usize, KeychainError> {
        check(service, None)?;
        let c = self.conn()?;
        let items = self.search(&c, Self::attributes(service, None))?;
        Self::delete_items(&c, &items)
    }
}
