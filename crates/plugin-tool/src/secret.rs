//! `secret` (internal): one Secret Service operation (on macOS, one
//! Keychain operation) for the session daemon, which links no GIO
//! (`docs/specs/remote-sessions.md` 3.2, 18.3).
//!
//! Reads one request in `crabitty_keychain::tool_wire`'s format from
//! standard input (bounded: at most [`REQUEST_MAX`] bytes are read, more is
//! refused), performs it against the Secret Service on the session bus
//! (`DBUS_SESSION_BUS_ADDRESS`, else `$XDG_RUNTIME_DIR/bus`; never
//! autolaunched) through the keychain crate's GIO client, and writes one
//! response to standard output.
//!
//! - `get`: status 0 with the value, 1 when absent; `set` and `delete`:
//!   status 0 (`delete` of an absent entry is not an error, as in the
//!   keychain); `purge`: status 0 with the number removed in decimal;
//!   `probe`: status 0 when the service answers and its default
//!   collection is not locked.
//! - Status 2 (unavailable): no session bus, no Secret Service, no default
//!   collection. Status 4 (locked): the default collection is locked
//!   (`probe`), or an unlock prompt was dismissed. Status 3 (failed):
//!   anything else, including a request that does not decode, is over its
//!   caps, or names a malformed entry.
//! - A locked item is unlocked through the keyring's own prompt, as for
//!   the GUI (the keychain crate waits for the user up to its limit).
//! - On macOS the request is served from the login keychain with the
//!   Keychain's questions turned off for this process: a keychain that is
//!   locked, or an entry that asks to allow this program, is status 4
//!   (locked) with a sentence, never a dialog nobody sees. `probe` is
//!   status 0 when the login keychain exists and can be searched.
//! - Nothing is logged: neither the value nor the entry's name reach
//!   standard error. The value leaves only in the response of a `get`.
//!
//! Exit status (no status is fixed by the specification; the `net-fetch`
//! convention): 0 when a response was written (its status says what
//! happened), 1 when standard input or output failed, 2 for arguments.

use std::io::{Read as _, Write as _};
use std::process::ExitCode;

use crabitty_keychain::tool_wire::{
    self, NAME_MAX, SecretRequest, SecretResponse, SecretStatus, VALUE_MAX,
};
use crabitty_keychain::{Keychain, KeychainError};

/// The longest well-formed request: magic, op, two names and a value,
/// each with its length prefix.
pub const REQUEST_MAX: usize = 4 + 1 + 2 * (4 + NAME_MAX) + 4 + VALUE_MAX;

/// Reads at most `max` bytes; `None` when there are more.
pub(crate) fn read_bounded(r: impl std::io::Read, max: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut input = Vec::new();
    r.take(max as u64 + 1).read_to_end(&mut input)?;
    Ok((input.len() <= max).then_some(input))
}

/// Cuts `s` to at most `max` bytes on a character boundary.
pub(crate) fn clip(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

fn reply(status: SecretStatus, message: impl Into<String>) -> SecretResponse {
    SecretResponse {
        status,
        value_or_message: clip(message.into(), VALUE_MAX),
    }
}

// Used where the helper serves a store: the Secret Service, the Keychain.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn from_error(e: &KeychainError) -> SecretResponse {
    match e {
        KeychainError::Unavailable(_) => reply(SecretStatus::Unavailable, e.to_string()),
        KeychainError::Cancelled | KeychainError::Locked(_) => {
            reply(SecretStatus::Locked, e.to_string())
        }
        KeychainError::Invalid(_) | KeychainError::Failed(_) => {
            reply(SecretStatus::Failed, e.to_string())
        }
    }
}

/// Serves one decoded request with `kc` (`probe` with `probe`).
// Used where the helper serves a store: the Secret Service, the Keychain.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) fn serve(
    kc: &dyn Keychain,
    probe: impl FnOnce() -> Result<(), KeychainError>,
    req: &SecretRequest,
) -> SecretResponse {
    let entry = |service: &str, name: &str| crabitty_keychain::check(service, Some(name));
    let result = match req {
        SecretRequest::Get { service, name } => entry(service, name)
            .and_then(|()| kc.get(service, name))
            .map(|v| match v {
                // A value stored by another client may be longer than the wire
                // allows: refused rather than cut.
                Some(v) if v.len() > VALUE_MAX => reply(
                    SecretStatus::Failed,
                    format!("the stored value is longer than {VALUE_MAX} bytes"),
                ),
                Some(v) => SecretResponse {
                    status: SecretStatus::Ok,
                    value_or_message: v,
                },
                None => reply(SecretStatus::NotFound, ""),
            }),
        SecretRequest::Set {
            service,
            name,
            value,
        } => entry(service, name)
            .and_then(|()| kc.set(service, name, value))
            .map(|()| reply(SecretStatus::Ok, "")),
        SecretRequest::Delete { service, name } => entry(service, name)
            .and_then(|()| kc.delete(service, name))
            .map(|()| reply(SecretStatus::Ok, "")),
        SecretRequest::Probe => probe().map(|()| reply(SecretStatus::Ok, "")),
        SecretRequest::Purge { service } => crabitty_keychain::check(service, None)
            .and_then(|()| kc.purge(service))
            .map(|n| reply(SecretStatus::Ok, n.to_string())),
    };
    result.unwrap_or_else(|e| from_error(&e))
}

/// Answers one encoded request (`None` input: over the cap).
pub(crate) fn answer(input: Option<&[u8]>) -> SecretResponse {
    let Some(input) = input else {
        return reply(
            SecretStatus::Failed,
            format!("bad request: longer than {REQUEST_MAX} bytes"),
        );
    };
    match tool_wire::decode_request(input) {
        Ok(req) => platform::serve(&req),
        Err(e) => reply(SecretStatus::Failed, format!("bad request: {e}")),
    }
}

/// `secret`: request on standard input, response on standard output.
pub fn main(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: secret < request");
        return ExitCode::from(2);
    }
    let Ok(input) = read_bounded(std::io::stdin().lock(), REQUEST_MAX) else {
        return ExitCode::from(1);
    };
    let response = answer(input.as_deref());
    let mut out = std::io::stdout().lock();
    if out
        .write_all(&tool_wire::encode_response(&response))
        .and_then(|()| out.flush())
        .is_err()
    {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(target_os = "linux")]
mod platform {
    use crabitty_keychain::KeychainError;
    use crabitty_keychain::secret_service::{SecretService, session_address};
    use crabitty_keychain::tool_wire::{SecretRequest, SecretResponse};
    use gio::glib;
    use gio::prelude::*;

    const CALL_MS: i32 = 10_000;

    pub(super) fn serve(req: &SecretRequest) -> SecretResponse {
        super::serve(&SecretService::session(), probe, req)
    }

    fn unavailable(m: &str) -> KeychainError {
        KeychainError::Unavailable(m.to_owned())
    }

    fn call_failed(e: &glib::Error) -> KeychainError {
        if e.matches(gio::DBusError::ServiceUnknown)
            || e.matches(gio::DBusError::NameHasNoOwner)
            || e.matches(gio::DBusError::UnknownObject)
        {
            return unavailable("the Secret Service is not running in this session");
        }
        KeychainError::Failed(e.message().to_owned())
    }

    /// The Secret Service answers on the session bus, has a default
    /// collection, and that collection is not locked. A service that does
    /// not expose the collection's `Locked` property (Secret Service API
    /// 0.2 defines it) counts as unlocked: `get` and `set` still go
    /// through the keyring's own unlock prompt.
    fn probe() -> Result<(), KeychainError> {
        let address = session_address().ok_or_else(|| unavailable("there is no session bus"))?;
        let bus = gio::DBusConnection::for_address_sync(
            &address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
            None::<&gio::Cancellable>,
        )
        .map_err(|e| KeychainError::Unavailable(format!("no session bus ({})", e.message())))?;
        let call = |path: &str, iface: &str, method: &str, args: glib::Variant, ty: &str| {
            bus.call_sync(
                Some("org.freedesktop.secrets"),
                path,
                iface,
                method,
                Some(&args),
                Some(glib::VariantTy::new(ty).expect("reply type")),
                gio::DBusCallFlags::NO_AUTO_START,
                CALL_MS,
                None::<&gio::Cancellable>,
            )
        };
        let alias = call(
            "/org/freedesktop/secrets",
            "org.freedesktop.Secret.Service",
            "ReadAlias",
            ("default",).to_variant(),
            "(o)",
        )
        .map_err(|e| call_failed(&e))?;
        let collection = alias
            .child_value(0)
            .get::<glib::variant::ObjectPath>()
            .ok_or_else(|| KeychainError::Failed("ReadAlias: unexpected reply".into()))?;
        if collection.as_str() == "/" {
            return Err(unavailable("the keyring has no default collection"));
        }
        let locked = call(
            collection.as_str(),
            "org.freedesktop.DBus.Properties",
            "Get",
            ("org.freedesktop.Secret.Collection", "Locked").to_variant(),
            "(v)",
        )
        .ok()
        .and_then(|r| r.child_value(0).as_variant())
        .and_then(|v| v.get::<bool>());
        let _ = bus.close_sync(None::<&gio::Cancellable>);
        if locked == Some(true) {
            return Err(KeychainError::Locked(
                "the default collection is locked".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use crabitty_keychain::macos::MacKeychain;
    use crabitty_keychain::tool_wire::{SecretRequest, SecretResponse};

    pub(super) fn serve(req: &SecretRequest) -> SecretResponse {
        let kc = MacKeychain::new();
        super::serve(&kc, || kc.probe(), req)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use crabitty_keychain::tool_wire::{SecretRequest, SecretResponse, SecretStatus};

    /// The helper serves the Secret Service and the macOS Keychain only;
    /// elsewhere the daemon uses its platform's store directly (spec 18.3).
    pub(super) fn serve(_: &SecretRequest) -> SecretResponse {
        super::reply(
            SecretStatus::Unavailable,
            "the secret helper serves the Secret Service and the macOS Keychain, which this \
             platform does not have",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Mem(Mutex<HashMap<(String, String), String>>);

    impl Keychain for Mem {
        fn get(&self, s: &str, n: &str) -> Result<Option<String>, KeychainError> {
            Ok(self.0.lock().unwrap().get(&(s.into(), n.into())).cloned())
        }
        fn set(&self, s: &str, n: &str, v: &str) -> Result<(), KeychainError> {
            self.0
                .lock()
                .unwrap()
                .insert((s.into(), n.into()), v.into());
            Ok(())
        }
        fn delete(&self, s: &str, n: &str) -> Result<(), KeychainError> {
            self.0.lock().unwrap().remove(&(s.into(), n.into()));
            Ok(())
        }
        fn purge(&self, _: &str) -> Result<usize, KeychainError> {
            Ok(0)
        }
    }

    fn get(kc: &Mem, s: &str, n: &str) -> SecretResponse {
        serve(
            kc,
            || Ok(()),
            &SecretRequest::Get {
                service: s.into(),
                name: n.into(),
            },
        )
    }

    #[test]
    fn operations_map_to_statuses() {
        let kc = Mem::default();
        assert_eq!(get(&kc, "svc", "k").status, SecretStatus::NotFound);
        let set = SecretRequest::Set {
            service: "svc".into(),
            name: "k".into(),
            value: "v".into(),
        };
        assert_eq!(serve(&kc, || Ok(()), &set).status, SecretStatus::Ok);
        assert_eq!(get(&kc, "svc", "k").value_or_message, "v");
        // Malformed entries are refused before the keychain sees them.
        assert_eq!(get(&kc, "a/b", "k").status, SecretStatus::Failed);
        assert_eq!(get(&kc, "svc", "").status, SecretStatus::Failed);
        // A stored value over the wire's cap is refused, not cut.
        kc.set("svc", "big", &"x".repeat(VALUE_MAX + 1)).unwrap();
        let big = get(&kc, "svc", "big");
        assert_eq!(big.status, SecretStatus::Failed);
        assert!(!big.value_or_message.contains("xxx"));
        // A locked keyring and a dismissed prompt are `locked`, never
        // `unavailable` (the chain must not move on, spec 18.3).
        let locked = serve(&kc, || Err(KeychainError::Cancelled), &SecretRequest::Probe);
        assert_eq!(locked.status, SecretStatus::Locked);
        let locked = serve(
            &kc,
            || Err(KeychainError::Locked("x".into())),
            &SecretRequest::Probe,
        );
        assert_eq!(locked.status, SecretStatus::Locked);
        let gone = serve(
            &kc,
            || Err(KeychainError::Unavailable("x".into())),
            &SecretRequest::Probe,
        );
        assert_eq!(gone.status, SecretStatus::Unavailable);
        // Purge answers the count.
        let purge = |s: &str| serve(&kc, || Ok(()), &SecretRequest::Purge { service: s.into() });
        let r = purge("svc");
        assert_eq!(
            (r.status, r.value_or_message.as_str()),
            (SecretStatus::Ok, "0")
        );
        assert_eq!(purge("a/b").status, SecretStatus::Failed);
    }

    #[test]
    fn oversize_input_is_refused() {
        let r = answer(None);
        assert_eq!(r.status, SecretStatus::Failed);
        let mut long = vec![0u8; REQUEST_MAX + 10];
        long[..4].copy_from_slice(b"HSS1");
        assert_eq!(read_bounded(&long[..], REQUEST_MAX).unwrap(), None);
        assert!(
            read_bounded(&long[..REQUEST_MAX], REQUEST_MAX)
                .unwrap()
                .is_some()
        );
        assert_eq!(clip("aé".into(), 2), "a");
    }
}
