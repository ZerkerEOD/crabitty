//! A plugin channel's own endpoint (spec 14.1): the host its options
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
                .is_ok_and(hermitty_plugin_host::net::is_special)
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

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_plugin_api::Capability;
    use hermitty_plugin_host::net::{Pattern, Url};

    /// The table shared with the bundled plugins' tests.
    const TABLES: [&str; 2] = [
        include_str!("../../../../plugins/notify-channels/tests/endpoint_hosts.json"),
        include_str!("../../../../plugins/notify-email/tests/endpoint_hosts.json"),
    ];

    #[test]
    fn the_shared_tables_agree() {
        let mut cases: Vec<Value> = Vec::new();
        for t in TABLES {
            let more: Vec<Value> = serde_json::from_str(t).expect("the table parses");
            assert!(more.len() >= 10);
            cases.extend(more);
        }
        for c in &cases {
            let kind = c["kind"].as_str().unwrap();
            let options = c["options"].to_string();
            let want = c["host"].as_str();
            assert_eq!(
                channel_endpoint_host(kind, &options).as_deref(),
                want,
                "{kind} {options}"
            );
            let want_port = c.get("port").and_then(Value::as_u64);
            assert_eq!(
                channel_endpoint(kind, &options).map(|e| u64::from(e.port)),
                want_port,
                "port of {kind} {options}"
            );
        }
    }

    fn grant(kind: &str, options: &str, allow_private: bool) -> Option<String> {
        DeliveryEndpoint::for_channel(kind, options, allow_private)
            .grant
            .map(|e| e.capability())
    }

    #[test]
    fn allow_private_host_only_when_set() {
        let o = r#"{"topic":"a","server":"https://NTFY.lan:8080/base"}"#;
        let on = DeliveryEndpoint::for_channel("ntfy", o, true);
        assert_eq!(on.allow_private_host.as_deref(), Some("ntfy.lan"));
        let off = DeliveryEndpoint::for_channel("ntfy", o, false);
        assert_eq!(off.allow_private_host, None);
        assert_eq!(
            DeliveryEndpoint::for_channel("slack", "{}", true),
            DeliveryEndpoint::default()
        );
        let mail = r#"{"host":"Mail.LAN","from":"a@b","to":"c@d"}"#;
        assert_eq!(
            DeliveryEndpoint::for_channel(EMAIL_KIND, mail, true)
                .allow_private_host
                .as_deref(),
            Some("mail.lan")
        );
        assert_eq!(
            DeliveryEndpoint::for_channel(EMAIL_KIND, mail, false).allow_private_host,
            None
        );
    }

    #[test]
    fn grants_name_exactly_one_endpoint() {
        let cases = [
            (
                "ntfy",
                r#"{"server":"https://ntfy.example.org"}"#,
                false,
                "net:https://ntfy.example.org:443/*",
            ),
            (
                "gotify",
                r#"{"server":"https://Push.Example.org:8443/g/"}"#,
                false,
                "net:https://push.example.org:8443/*",
            ),
            (
                "matrix",
                r#"{"homeserver":"https://[2001:db9::1]:8448"}"#,
                false,
                "net:https://[2001:db9::1]:8448/*",
            ),
            (
                "webhook",
                r#"{"url":"https://hooks.example.org/x?token=abc"}"#,
                false,
                "net:https://hooks.example.org:443/*",
            ),
            (
                "webhook",
                r#"{"url":"http://10.0.0.5:8080/hook"}"#,
                true,
                "net:http://10.0.0.5:8080/*",
            ),
            (
                "ntfy",
                r#"{"server":"https://ntfy.lan"}"#,
                true,
                "net:https://ntfy.lan:443/*",
            ),
            (
                EMAIL_KIND,
                r#"{"host":"smtp.example.org"}"#,
                false,
                "net.connect:smtp.example.org:587",
            ),
            (
                EMAIL_KIND,
                r#"{"host":"smtp.example.org","tls":"implicit"}"#,
                false,
                "net.connect:smtp.example.org:465",
            ),
            (
                EMAIL_KIND,
                r#"{"host":"smtp.example.org","port":"2525"}"#,
                false,
                "net.connect:smtp.example.org:2525",
            ),
            (
                EMAIL_KIND,
                r#"{"host":"192.168.1.2","port":25}"#,
                true,
                "net.connect:192.168.1.2:25",
            ),
        ];
        for (kind, o, private, want) in cases {
            let got = grant(kind, o, private);
            assert_eq!(got.as_deref(), Some(want), "{kind} {o}");
            // The host's own parser reads it as one exact grant.
            assert!(Capability::parse(want).is_ok(), "{want}");
        }
    }

    #[test]
    fn a_net_grant_admits_its_origin_only() {
        let g = grant(
            "gotify",
            r#"{"server":"https://push.example.org:8443/g"}"#,
            false,
        )
        .unwrap();
        let p = Pattern::parse(g.strip_prefix("net:").unwrap()).unwrap();
        let ok = |u: &str| p.matches(&Url::parse(u).unwrap());
        assert!(ok("https://push.example.org:8443/g/message"));
        assert!(ok("https://PUSH.example.org:8443/other?x"));
        assert!(!ok("https://push.example.org/g/message"));
        assert!(!ok("http://push.example.org:8443/g/message"));
        assert!(!ok("https://evil.push.example.org:8443/"));
        assert!(!ok("https://push.example.org.evil:8443/"));
        // Not a literal pattern: special addresses stay refused.
        assert!(!p.names_host_literally());
    }

    #[test]
    fn a_connect_grant_admits_its_target_only() {
        let g = grant(
            EMAIL_KIND,
            r#"{"host":"smtp.example.org","port":2525}"#,
            false,
        )
        .unwrap();
        let c = Capability::parse(&g).unwrap();
        assert!(c.admits_connect("smtp.example.org", 2525));
        assert!(c.admits_connect("SMTP.example.org", 2525));
        assert!(!c.admits_connect("smtp.example.org", 25));
        assert!(!c.admits_connect("example.org", 2525));
    }

    #[test]
    fn refused_for_malformed_or_odd_input() {
        for (kind, o) in [
            ("ntfy", "{}"),
            ("ntfy", "not json"),
            ("ntfy", "[1]"),
            ("ntfy", r#"{"server":""}"#),
            ("ntfy", r#"{"server":7}"#),
            ("ntfy", r#"{"server":7,"url":"https://a.example"}"#),
            ("webhook", r#"{"url":"https://user:pw@hooks.example.org/"}"#),
            ("webhook", r#"{"url":"https://@hooks.example.org/"}"#),
            ("webhook", r#"{"url":"https:///x"}"#),
            ("webhook", r#"{"url":"https://:443/x"}"#),
            ("webhook", r#"{"url":"https://h.example:0/"}"#),
            ("webhook", r#"{"url":"https://h.example:65536/"}"#),
            ("webhook", r#"{"url":"https://h.example:+443/"}"#),
            ("webhook", r#"{"url":"https://h.example:/"}"#),
            ("webhook", r#"{"url":"https://*.example.org/"}"#),
            ("webhook", r#"{"url":"https://h.example/#f"}"#),
            ("webhook", r#"{"url":"https://h.example\\@evil/"}"#),
            ("webhook", r#"{"url":"https://h .example/"}"#),
            ("webhook", r#"{"url":"https://hé.example/"}"#),
            ("webhook", r#"{"url":"ftp://h.example/"}"#),
            ("webhook", r#"{"url":"h.example/x"}"#),
            ("webhook", r#"{"url":"https://[zz]/"}"#),
            ("webhook", r#"{"url":"https://[::1/"}"#),
            ("webhook", r#"{"url":"https://-h.example/"}"#),
            ("webhook", r#"{"url":"https://2130706433/"}"#),
            ("webhook", r#"{"url":"https://127.1/"}"#),
            ("webhook", r#"{"url":"https://0x7f.0.0.1/"}"#),
            (EMAIL_KIND, "{}"),
            (EMAIL_KIND, r#"{"host":"user@smtp.example.org"}"#),
            (EMAIL_KIND, r#"{"host":"smtp.example.org:25"}"#),
            (EMAIL_KIND, r#"{"host":"::1"}"#),
            (EMAIL_KIND, r#"{"host":"smtp.example.org","port":0}"#),
            (EMAIL_KIND, r#"{"host":"smtp.example.org","port":70000}"#),
            (EMAIL_KIND, r#"{"host":"smtp.example.org","port":-25}"#),
            (EMAIL_KIND, r#"{"host":"smtp.example.org","port":"25x"}"#),
            (EMAIL_KIND, r#"{"host":"smtp.example.org","tls":"none"}"#),
            (EMAIL_KIND, r#"{"host":"127.1"}"#),
        ] {
            for private in [false, true] {
                let d = DeliveryEndpoint::for_channel(kind, o, private);
                assert_eq!(d.grant, None, "{kind} {o}");
            }
        }
    }

    #[test]
    fn private_hosts_need_allow_private() {
        for (kind, o) in [
            ("webhook", r#"{"url":"https://10.0.0.5/hook"}"#),
            ("webhook", r#"{"url":"https://127.0.0.1:8080/"}"#),
            ("webhook", r#"{"url":"https://[::1]:8080/"}"#),
            ("webhook", r#"{"url":"https://[::ffff:192.168.0.1]/"}"#),
            ("webhook", r#"{"url":"https://169.254.169.254/latest"}"#),
            ("ntfy", r#"{"server":"https://localhost:2586"}"#),
            ("ntfy", r#"{"server":"http://ntfy.lan"}"#),
            (EMAIL_KIND, r#"{"host":"127.0.0.1"}"#),
            (EMAIL_KIND, r#"{"host":"localhost"}"#),
            (EMAIL_KIND, r#"{"host":"10.1.2.3","port":25}"#),
        ] {
            assert_eq!(grant(kind, o, false), None, "{kind} {o}");
            assert!(grant(kind, o, true).is_some(), "{kind} {o}");
        }
        // A public address literal needs no exception.
        assert!(grant("webhook", r#"{"url":"https://198.51.99.7/"}"#, false).is_some());
    }

    #[test]
    fn messages_lose_url_paths_and_the_secret() {
        let m = "denied: net:https://api.telegram.org:443/bot123:ABC/sendMessage?x=1 (not granted)";
        assert_eq!(
            redact_message(m, None),
            "denied: net:https://api.telegram.org:443/<redacted> (not granted)"
        );
        assert_eq!(
            redact_message("HTTPS://u:p@h.example/x\"tail", None),
            "HTTPS://h.example/<redacted>\"tail"
        );
        assert_eq!(
            redact_message(
                "see http://h.example and https://hooks.slack.com/services/T/B/X",
                None
            ),
            "see http://h.example and https://hooks.slack.com/<redacted>"
        );
        assert_eq!(
            redact_message("bad token tok-123 at end", Some("tok-123")),
            "bad token <redacted> at end"
        );
        assert_eq!(redact_message("plain", Some("")), "plain");
        assert_eq!(redact_message("https://", None), "https://");
    }
}
