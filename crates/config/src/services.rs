//! The Phase 6 tables (`docs/specs/supporter-services.md` section 19):
//! `[sessiond.listen]` (the daemon's network listener), `[broker]` (the
//! daemon's link to a hosted channel), `[services]` (the sync and tunnel
//! service addresses) and `[sync]` (settings sync on this device). The new
//! `notify.accept_managed` key is in [`crate::remote::Notify`].
//!
//! Service addresses never hold a credential: the file keeps the address
//! only, and a credential pasted with it goes to the system key store
//! (spec 9.5, principle 6). The validator refuses an address with a user
//! name or password part, without repeating it in the message, and the
//! `Debug` form of every table that holds an address masks that part
//! anyway ([`redact_url`]).
//!
//! Every check here runs twice, like the Phase 5 ones: in the TOML
//! validator (errors with line and column) and in [`crate::validate`] for
//! decoded snapshots.

use std::borrow::Cow;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::units::Duration;

// ================================================================ [sessiond.listen]

/// `[sessiond.listen]`: the daemon's network listener (TLS with paired
/// devices). Off by default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SessiondListen {
    /// Let paired devices connect to sessions on this computer over the
    /// network. Connections are encrypted, and only paired devices are
    /// accepted. Turning this off closes every such connection.
    pub enabled: bool,
    /// The address and port to accept connections on, such as
    /// "192.168.1.5:7443" or "[fd00::5]:7443". Local, private and VPN
    /// addresses are accepted; any other address needs "Allow public
    /// addresses".
    pub address: String,
    /// Allow listening on every network interface ("0.0.0.0" or "::") or on
    /// a public address. This computer may then be reachable from the
    /// internet.
    pub allow_public_bind: PublicBind,
}

/// `sessiond.listen.allow_public_bind`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum PublicBind {
    /// Wildcard and public addresses are refused.
    #[default]
    #[serde(rename = "")]
    Refuse,
    /// Wildcard and public addresses are allowed: the daemon may then be
    /// reachable from the internet.
    #[serde(rename = "i-understand")]
    Allow,
}

impl PublicBind {
    /// Whether wildcard and public addresses are allowed.
    pub const fn allowed(self) -> bool {
        matches!(self, Self::Allow)
    }
}

// ================================================================ [broker]

/// `[broker]`: this daemon's link to a hosted channel (the broker that
/// relays encrypted connections from paired devices). Off by default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Broker {
    /// Register with the tunnel service above, so paired devices can reach
    /// this computer from any network. The service only passes on encrypted
    /// traffic.
    pub enabled: bool,
    /// Allow an unencrypted "ws://" tunnel address on a private or
    /// link-local network, for a tunnel service without a trusted
    /// certificate. Connection details then cross that network unencrypted;
    /// sessions stay encrypted end to end.
    pub allow_plain_private: bool,
}

// ================================================================ [services]

/// `[services]`: the addresses of the sync and tunnel services. The relay
/// keeps `relay.url`. Addresses only: a credential belongs in the system
/// key store, never in this file.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Services {
    /// Address of the settings sync service. It starts with "https://";
    /// "http://" works only for this computer. When empty, sync is off and
    /// no request is made. To use an address that includes an access key,
    /// paste it on the Services page, which keeps the key in the system key
    /// store.
    pub sync: String,
    /// Address of the tunnel service that lets paired devices reach this
    /// computer from any network. It starts with "https://"; "http://"
    /// works only for this computer. When empty, no tunnel is used. To use
    /// an address that includes an access key, paste it on the Services
    /// page, which keeps the key in the system key store.
    pub tunnel: String,
}

impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Services")
            .field("sync", &redact_url(&self.sync))
            .field("tunnel", &redact_url(&self.tunnel))
            .finish()
    }
}

// ================================================================ [sync]

/// `[sync]`: encrypted settings sync on this device. Off by default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SettingsSync {
    /// Sync your settings, themes and the files plugins choose with your
    /// other devices through the sync service. Everything is encrypted on
    /// this device first. Settings that describe this computer, and
    /// local.toml, are never synced.
    pub enabled: bool,
    /// How often to look for changes made on your other devices, from "1m"
    /// to "24h". Changes made here are sent within seconds.
    pub interval: Duration,
}

impl Default for SettingsSync {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_secs(600),
        }
    }
}

// ================================================================ checks

/// Longest service address, in bytes (the relay's limit).
pub const MAX_SERVICE_URL_BYTES: usize = crate::remote::MAX_URL_BYTES;
/// Longest path of a service address, in bytes (spec 9.5).
pub const MAX_SERVICE_PATH_BYTES: usize = 256;
/// Longest `sessiond.listen.address`, in bytes (`[` + 45 + `]:` + 5).
pub const MAX_LISTEN_ADDRESS_BYTES: usize = 64;

/// `url` with any user name or password part replaced by `••••`, for
/// `Debug` output, logs and display (`https://••••@host/x`). Everything
/// before the last `@` of the authority (the part after `://`, or the
/// whole start of the string when there is no scheme, up to the first `/`,
/// `?` or `#`) is masked. Other strings are returned unchanged.
pub fn redact_url(url: &str) -> Cow<'_, str> {
    let start = url.find("://").map_or(0, |i| i + 3);
    let rest = &url[start..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => Cow::Owned(format!("{}••••{}", &url[..start], &rest[at..])),
        None => Cow::Borrowed(url),
    }
}

/// `text` with every user-information part masked: the characters before
/// each `@` back to the previous quote, space, `/` or `=` (or the start)
/// become `••••`. For echoing a `-o` override in a message without the
/// credential an address in it might carry (`https://KEY@host`,
/// `KEY@host`).
pub(crate) fn mask_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c == '@' {
            let seg = &text[start..i];
            let cut = seg
                .rfind(['"', '\'', ' ', '\t', '/', '='])
                .map_or(0, |j| j + 1);
            out.push_str(&seg[..cut]);
            if cut < seg.len() {
                out.push_str("••••");
            }
            out.push('@');
            start = i + 1;
        }
    }
    out.push_str(&text[start..]);
    out
}

/// Why `url` is not a usable service address for the key `key`
/// (`services.sync`): empty, or `https://` or `http://`, a host with an
/// optional port, and an optional path of at most 256 bytes; no query or
/// fragment; printable ASCII; at most 2048 bytes; and never a user name or
/// password (spec 9.5: the credential goes to the key store). Whether a
/// plain `http` address is allowed depends on where it resolves and is
/// checked by the daemon. The message never repeats the address.
pub fn service_url_error(key: &str, url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let bad = |why: &str| Some(format!("`{key}` {why}"));
    if url.len() > MAX_SERVICE_URL_BYTES {
        return bad(&format!("is at most {MAX_SERVICE_URL_BYTES} bytes"));
    }
    if !url.bytes().all(|b| b.is_ascii_graphic()) {
        return bad("must be printable ASCII without spaces");
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return bad("must start with https:// or http://");
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if authority.contains('@') {
        return bad(
            "must not contain a credential: paste the address on the services page or give it \
             to the `service set` command, which keep the credential in the system key store",
        );
    }
    if rest.contains(['?', '#']) {
        return bad("must not have a query or fragment");
    }
    if path.len() > MAX_SERVICE_PATH_BYTES {
        return bad(&format!(
            "has a path longer than {MAX_SERVICE_PATH_BYTES} bytes"
        ));
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((addr, port)) if addr.parse::<std::net::Ipv6Addr>().is_ok() => {
                return port_error(port).and_then(bad);
            }
            _ => return bad("has an invalid IPv6 address"),
        },
        None => match authority.rsplit_once(':') {
            Some((h, port)) => {
                if let Some(e) = port_error(&format!(":{port}")) {
                    return bad(e);
                }
                h
            }
            None => authority,
        },
    };
    if host.is_empty() {
        return bad("has no host");
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return bad("has an invalid host name");
    }
    None
}

/// Why `port` (empty, or `:` and 1 to 65535) is not a port.
fn port_error(port: &str) -> Option<&'static str> {
    if port.is_empty() {
        return None;
    }
    match port.strip_prefix(':').map(str::parse::<u16>) {
        Some(Ok(p)) if p != 0 => None,
        _ => Some("has an invalid port"),
    }
}

/// Why `address` is not a usable `sessiond.listen.address`: empty, or an
/// explicit IP address and a port from 1 to 65535 ("192.168.1.5:7443",
/// "[fd00::5]:7443"); no host names. Whether the address may be bound
/// (wildcard and public addresses need `allow_public_bind`) is the
/// daemon's check when it binds.
pub fn listen_address_error(address: &str) -> Option<String> {
    if address.is_empty() {
        return None;
    }
    if address.len() > MAX_LISTEN_ADDRESS_BYTES {
        return Some(format!(
            "`sessiond.listen.address` is at most {MAX_LISTEN_ADDRESS_BYTES} bytes"
        ));
    }
    match address.parse::<std::net::SocketAddr>() {
        Ok(a) if a.port() != 0 => None,
        Ok(_) => Some("`sessiond.listen.address` needs a port from 1 to 65535".into()),
        Err(_) => Some(
            "`sessiond.listen.address` must be an IP address and a port, like \
             \"192.168.1.5:7443\" or \"[fd00::5]:7443\""
                .into(),
        ),
    }
}

/// The checks of the Phase 6 tables on a resolved configuration (for
/// [`crate::validate`]).
pub(crate) fn validate(c: &crate::Config) -> Result<(), String> {
    let fail = |e: Option<String>| e.map_or(Ok(()), Err);
    fail(listen_address_error(&c.sessiond.listen.address))?;
    fail(service_url_error("services.sync", &c.services.sync))?;
    fail(service_url_error("services.tunnel", &c.services.tunnel))?;
    let (min, max) = crate::keys::duration_range("sync.interval");
    if !(min..=max).contains(&c.sync.interval.as_millis()) {
        return Err("`sync.interval` is out of range".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_urls() {
        for ok in [
            "",
            "https://sync.example",
            "https://sync.example:8443/base/v",
            "http://127.0.0.1:8787",
            "http://[::1]:8787/",
            "https://[2001:db8::1]",
            "https://a_b.example",
        ] {
            assert_eq!(service_url_error("services.sync", ok), None, "{ok}");
        }
        for bad in [
            "sync.example",
            "ftp://x",
            "https://",
            "https:///x",
            "https://x/?a=1",
            "https://x/#f",
            "https://x y",
            "https://é.example",
            "https://x:0",
            "https://x:65536",
            "https://x:port",
            "https://[::1",
            "https://[zz::1]",
            "https://[::1]x",
            "https://x%41",
        ] {
            assert!(service_url_error("services.sync", bad).is_some(), "{bad:?}");
        }
        let long_path = format!("https://x/{}", "p".repeat(MAX_SERVICE_PATH_BYTES));
        assert!(service_url_error("services.tunnel", &long_path).is_some());
        let long = format!("https://{}", "h".repeat(MAX_SERVICE_URL_BYTES));
        assert!(service_url_error("services.tunnel", &long).is_some());
    }

    /// A credential in the address is refused, and the message names the
    /// key but never the credential.
    #[test]
    fn credentials_are_refused_without_being_repeated() {
        for url in [
            "https://TESTKEY-abc123@sync.example",
            "https://user:TESTKEY-abc123@sync.example/x",
            "http://TESTKEY-abc123@127.0.0.1:8787",
            "https://TESTKEY-abc123@[::1]/",
        ] {
            let e = service_url_error("services.tunnel", url).expect(url);
            assert!(e.contains("services.tunnel"), "{e}");
            assert!(e.contains("credential"), "{e}");
            assert!(!e.contains("TESTKEY"), "{e}");
            assert!(!e.contains("abc123"), "{e}");
        }
    }

    #[test]
    fn redaction() {
        assert_eq!(
            redact_url("https://TESTKEY-x@host:1/p@q"),
            "https://••••@host:1/p@q"
        );
        assert_eq!(redact_url("https://u:p@h@host"), "https://••••@host");
        assert_eq!(redact_url("TESTKEY-x@host"), "••••@host");
        assert_eq!(redact_url("https://host/a@b"), "https://host/a@b");
        assert_eq!(redact_url(""), "");
        let s = Services {
            sync: "https://TESTKEY-one@a.example".into(),
            tunnel: "TESTKEY-two@b.example".into(),
        };
        let d = format!("{s:?} {s:#?}");
        assert!(!d.contains("TESTKEY"), "{d}");
        assert!(d.contains("a.example") && d.contains("b.example"), "{d}");
    }

    #[test]
    fn userinfo_is_masked_in_text() {
        assert_eq!(
            mask_userinfo("services.sync=\"https://u:TESTKEY-1@h/x@y\""),
            "services.sync=\"https://••••@h/••••@y\""
        );
        assert_eq!(mask_userinfo("a='TESTKEY-2@h'"), "a='••••@h'");
        assert_eq!(mask_userinfo("@@x"), "@@x");
        assert_eq!(mask_userinfo("font.size=12"), "font.size=12");
        assert_eq!(mask_userinfo("é@ü"), "••••@ü");
    }

    #[test]
    fn listen_addresses() {
        for ok in [
            "",
            "127.0.0.1:7443",
            "192.168.1.5:1",
            "100.64.0.1:65535",
            "[::1]:7443",
            "[fd00::5]:7443",
            "0.0.0.0:7443",
        ] {
            assert_eq!(listen_address_error(ok), None, "{ok}");
        }
        for bad in [
            "127.0.0.1",
            "127.0.0.1:0",
            "localhost:7443",
            "::1:7443",
            "[::1]",
            "1.2.3.4:99999",
            " 127.0.0.1:7443",
            "127.0.0.1:7443/x",
        ] {
            assert!(listen_address_error(bad).is_some(), "{bad:?}");
        }
        assert!(listen_address_error(&"1".repeat(65)).is_some());
    }

    #[test]
    fn defaults() {
        assert_eq!(SettingsSync::default().interval, Duration::from_secs(600));
        assert!(!PublicBind::default().allowed());
        assert!(PublicBind::Allow.allowed());
    }
}
