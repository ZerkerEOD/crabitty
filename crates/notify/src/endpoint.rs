//! A plugin channel's own endpoint (spec 14.1), shared by the daemon and
//! the GUI (local rules' plugin channels): the host its options
//! send to, the channel's `allow_private` exception for that host, and
//! the per-call grant that admits exactly that endpoint while one
//! `deliver` call runs (owner question 32).
//!
//! The endpoint is what the user wrote in `[notify.channel.options]`:
//! - the first of `server`, `homeserver` and `url` present (a non-empty
//!   string), parsed as an absolute `http(s)` URL with the bundled
//!   channel plugin's own rules (`notify_channels::endpoint_host`; the
//!   table in `plugins/notify-channels/tests/endpoint_hosts.json` runs
//!   against both functions);
//! - for the `email` kind, `host` and `port` (default 587, or 465 with
//!   `tls = "implicit"`), checked with the e-mail plugin's rules.
//!
//! The grant is strict: one endpoint, the exact scheme, host and port;
//! no wildcard, no user information; plain `http` and an address that is
//! private by its spelling (a loopback, private or other special IP
//! literal, or `localhost`) only with the channel's `allow_private`;
//! a numeric host that is not a canonical IPv4 address (`127.1`,
//! `2130706433`, `0x7f.0.0.1`) never. A name that resolves to a private
//! address is the broker's to refuse (the grant never names a host
//! "literally" in the broker's sense), unless `allow_private` names it.

use std::net::{IpAddr, Ipv6Addr};

use serde_json::{Map, Value};

/// The channel kind of the bundled e-mail plugin.
pub const EMAIL_KIND: &str = "email";

/// The option keys that carry an HTTP endpoint, in order.
pub const URL_KEYS: [&str; 3] = ["server", "homeserver", "url"];

/// How the plugin reaches the endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// `net.fetch` over HTTPS.
    Https,
    /// `net.fetch` over plain HTTP.
    Http,
    /// `net-connect.connect` (a socket; the plugin carries its own TLS).
    Connect,
}

/// One configured endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// How it is reached.
    pub transport: Transport,
    /// Host, lower case; an IPv6 address without brackets.
    pub host: String,
    /// Port (the scheme's default when the options give none).
    pub port: u16,
}

impl Endpoint {
    /// The capability string that admits exactly this endpoint, in the
    /// manifest's grammar: `net:https://host:port/*` (every path of that
    /// origin) or `net.connect:host:port`.
    pub fn capability(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.transport {
            Transport::Https => format!("net:https://{host}:{}/*", self.port),
            Transport::Http => format!("net:http://{host}:{}/*", self.port),
            Transport::Connect => format!("net.connect:{host}:{}", self.port),
        }
    }

    /// The host is private by its spelling: `localhost` or a loopback,
    /// private, link-local or other special address literal.
    pub fn names_a_private_address(&self) -> bool {
        self.host == "localhost"
            || self
                .host
                .parse::<IpAddr>()
                .is_ok_and(special_address)
    }
}

/// What one plugin delivery may reach beyond the plugin's manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeliveryEndpoint {
    /// The channel's `allow_private` exception: this exact host may
    /// resolve to private addresses during the call.
    pub allow_private_host: Option<String>,
    /// The per-call grant for the channel's own endpoint.
    pub grant: Option<Endpoint>,
}

impl DeliveryEndpoint {
    /// For a channel of `kind` with these options (JSON, as the plugin
    /// receives them) and its `allow_private` setting.
    pub fn for_channel(kind: &str, options_json: &str, allow_private: bool) -> Self {
        let endpoint = channel_endpoint(kind, options_json);
        Self {
            allow_private_host: endpoint
                .as_ref()
                .filter(|_| allow_private)
                .map(|e| e.host.clone()),
            grant: endpoint.and_then(|e| endpoint_grant(e, allow_private)),
        }
    }
}

/// The host a channel's options send to (`None` when they name none or
/// it does not parse). For the URL keys this is the bundled plugin's
/// `endpoint_host` wherever the options name the endpoint explicitly.
pub fn channel_endpoint_host(kind: &str, options_json: &str) -> Option<String> {
    channel_endpoint(kind, options_json).map(|e| e.host)
}

/// The endpoint a channel's options name.
pub fn channel_endpoint(kind: &str, options_json: &str) -> Option<Endpoint> {
    let v: Value = serde_json::from_str(options_json).ok()?;
    let o = v.as_object()?;
    if kind == EMAIL_KIND {
        return email_endpoint(o);
    }
    let raw = URL_KEYS.iter().find_map(|k| match o.get(*k) {
        Some(Value::String(s)) if !s.is_empty() => Some(Some(s.as_str())),
        None | Some(Value::Null | Value::String(_)) => None,
        // Present but not a string: the plugin refuses the options.
        Some(_) => Some(None),
    })??;
    parse_url(raw)
}

/// The grant for `e`, or `None` when it may not be granted.
fn endpoint_grant(e: Endpoint, allow_private: bool) -> Option<Endpoint> {
    if ambiguous_numeric_host(&e.host) {
        return None;
    }
    if !allow_private && (e.transport == Transport::Http || e.names_a_private_address()) {
        return None;
    }
    Some(e)
}

/// A host whose last label looks numeric but which is not an IP address
/// in canonical form: resolvers read `127.1` or `2130706433` as an
/// address, so the text would not say where the call goes.
fn ambiguous_numeric_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return false;
    }
    let last = host.trim_end_matches('.').rsplit('.').next().unwrap_or("");
    last.bytes().next().is_some_and(|b| b.is_ascii_digit())
        || last.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("0x"))
}

/// The bundled plugin's URL rules (`notify_channels::options::Url`):
/// `http(s)://host[:port][/path][?query]`, no user information, no
/// fragment, no whitespace, controls, backslashes or non-ASCII.
fn parse_url(s: &str) -> Option<Endpoint> {
    if s.len() > 2048
        || s.chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\' || !c.is_ascii())
    {
        return None;
    }
    let (scheme, rest) = s.split_once("://")?;
    let (transport, default_port) = match scheme.to_ascii_lowercase().as_str() {
        "https" => (Transport::Https, 443),
        "http" => (Transport::Http, 80),
        _ => return None,
    };
    if rest.contains('#') {
        return None;
    }
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    if authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        h.parse::<Ipv6Addr>().ok()?;
        let port = match after {
            "" => default_port,
            p => parse_port(p.strip_prefix(':')?)?,
        };
        (h.to_ascii_lowercase(), port)
    } else {
        let (h, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, parse_port(p)?),
            None => (authority, default_port),
        };
        if h.is_empty()
            || h.len() > 253
            || !h
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            || h.starts_with(['-', '.'])
        {
            return None;
        }
        (h.to_ascii_lowercase(), port)
    };
    Some(Endpoint {
        transport,
        host,
        port,
    })
}

fn parse_port(p: &str) -> Option<u16> {
    match p.parse::<u16>() {
        Ok(n) if n > 0 && p.bytes().all(|b| b.is_ascii_digit()) => Some(n),
        _ => None,
    }
}

/// The e-mail plugin's rules for `host`, `tls` and `port`
/// (`notify_email::options::Config::parse`): a host name or IPv4 address,
/// `starttls` (587) or `implicit` (465), a port 1 to 65535 as a number or
/// a decimal string.
fn email_endpoint(o: &Map<String, Value>) -> Option<Endpoint> {
    let s = |k: &str| match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(()),
    };
    let host = s("host").ok()??.to_ascii_lowercase();
    if !email_host(&host) {
        return None;
    }
    let default_port = match s("tls").ok()? {
        None | Some("starttls") => 587,
        Some("implicit") => 465,
        Some(_) => return None,
    };
    let port = match o.get("port") {
        None | Some(Value::Null) => default_port,
        Some(p) => p
            .as_u64()
            .or_else(|| p.as_str().and_then(|s| s.parse().ok()))
            .and_then(|n| u16::try_from(n).ok())
            .filter(|&n| n > 0)?,
    };
    Some(Endpoint {
        transport: Transport::Connect,
        host,
        port,
    })
}

/// `notify_email::options::valid_host` (a host name or IPv4 address).
fn email_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 255
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// A plugin's failure message made safe for the event log and `notify
/// test`: every `http(s)` URL keeps its scheme and authority and loses
/// its path and query (Telegram, Slack and Discord carry the token
/// there; the broker's denial names the full URL), user information is
/// dropped, and the channel's secret, when known, is replaced.
pub fn redact_message(message: &str, secret: Option<&str>) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(i) = find_scheme(rest) {
        out.push_str(&rest[..i]);
        let url = &rest[i..];
        let end = url
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
            .unwrap_or(url.len());
        let (whole, after) = url.split_at(end);
        let (scheme, tail) = whole.split_once("://").unwrap_or((whole, ""));
        let cut = tail.find(['/', '?', '#']).unwrap_or(tail.len());
        let authority = &tail[..cut];
        let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
        out.push_str(scheme);
        out.push_str("://");
        out.push_str(authority);
        if cut < tail.len() {
            out.push_str("/<redacted>");
        }
        rest = after;
    }
    out.push_str(rest);
    match secret {
        Some(s) if !s.is_empty() => out.replace(s, "<redacted>"),
        _ => out,
    }
}

/// The byte offset of the next `http://` or `https://` (any case).
fn find_scheme(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    let a = lower.find("https://");
    let b = lower.find("http://");
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Loopback, private, link-local, unspecified, multicast, shared and
/// documentation ranges: the plugin host's `net::is_special` (the plugin
/// broker refuses them unless named literally). This crate cannot depend on
/// the plugin host; the daemon's tests check that both agree.
#[must_use]
pub fn special_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            a.is_loopback()
                || a.is_private()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_broadcast()
                || a.is_multicast()
                || a.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || o[0] >= 240
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            if let Some(v4) = a.to_ipv4_mapped() {
                return special_address(IpAddr::V4(v4));
            }
            a.is_loopback()
                || a.is_unspecified()
                || a.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] & 0xffc0) == 0xfec0
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] == 0x0064 && s[1] == 0xff9b)
                || (s[0] == 0x2002)
        }
    }
}
