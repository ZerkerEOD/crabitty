//! The `email` channel's options:
//!
//! ```toml
//! [notify.channel.options]
//! host = "smtp.example.org"     # required: the submission server
//! port = 587                    # default 587 (starttls) or 465 (implicit)
//! tls = "starttls"              # "starttls" (RFC 3207) or "implicit" (RFC 8314)
//! from = "alerts@example.org"   # required
//! to = ["me@example.org"]       # required: 1 to 10 addresses (or one string)
//! username = "alerts@example.org" # optional: AUTH PLAIN with the channel's secret
//! helo = "build-host.example.org" # optional: the EHLO name (default "localhost")
//! ```
//!
//! There is no plain-text mode: the plugin never submits without TLS.
//! Every value that reaches a header or an SMTP command is checked here so
//! no option can inject a line (no CR, LF or other control character, no
//! spaces or angle brackets in addresses).

use serde_json::Value;

/// How TLS starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsMode {
    /// Plain connection, then `STARTTLS` (RFC 3207); refused if the server
    /// does not offer it.
    StartTls,
    /// TLS from the first byte (RFC 8314, port 465).
    Implicit,
}

/// Checked options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Server host name (lower case) or IP literal.
    pub host: String,
    /// Port.
    pub port: u16,
    /// TLS mode.
    pub tls: TlsMode,
    /// Envelope and header sender.
    pub from: String,
    /// Recipients.
    pub to: Vec<String>,
    /// AUTH user name, if any.
    pub username: Option<String>,
    /// EHLO name.
    pub helo: String,
}

/// Most recipients.
pub const MAX_RECIPIENTS: usize = 10;

const KEYS: &[&str] = &["host", "port", "tls", "from", "to", "username", "helo"];

/// An `addr-spec` (RFC 5321 `Mailbox`, ASCII): `local@domain`, a dot-atom
/// local part of at most 64 bytes and a host name of at most 255; no
/// quoted local parts, comments, spaces, angle brackets or controls.
pub fn valid_address(a: &str) -> bool {
    let Some((local, domain)) = a.rsplit_once('@') else {
        return false;
    };
    let atext = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b);
    let dot_atom = |s: &str, f: &dyn Fn(u8) -> bool| {
        !s.is_empty() && s.split('.').all(|p| !p.is_empty() && p.bytes().all(f))
    };
    !local.is_empty()
        && local.len() <= 64
        && a.len() <= 254
        && dot_atom(local, &atext)
        && valid_host(domain)
}

/// A host name (letters, digits, `-`, dots between labels) or an IPv4
/// literal; at most 255 bytes.
pub fn valid_host(h: &str) -> bool {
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

impl Config {
    /// Parses and checks the options JSON.
    pub fn parse(json: &str) -> Result<Self, String> {
        if json.len() > 16 * 1024 {
            return Err("the options are too long".into());
        }
        let v: Value = serde_json::from_str(if json.trim().is_empty() { "{}" } else { json })
            .map_err(|_| "the options are not valid JSON".to_string())?;
        let o = v.as_object().ok_or("the options must be a table")?;
        for k in o.keys() {
            if !KEYS.contains(&k.as_str()) {
                let shown: String = k.chars().filter(|c| !c.is_control()).take(40).collect();
                return Err(format!(
                    "unknown option {shown:?} (known: {})",
                    KEYS.join(", ")
                ));
            }
        }
        let s = |k: &str| -> Result<Option<&str>, String> {
            match o.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) if s.is_empty() => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.as_str())),
                Some(_) => Err(format!("option {k:?} must be a string")),
            }
        };
        let host = s("host")?.ok_or("option \"host\" is required")?;
        let host = host.to_ascii_lowercase();
        if !valid_host(&host) {
            return Err("option \"host\": a host name or IPv4 address".into());
        }
        let tls = match s("tls")? {
            None | Some("starttls") => TlsMode::StartTls,
            Some("implicit") => TlsMode::Implicit,
            Some(_) => return Err("option \"tls\": \"starttls\" or \"implicit\"".into()),
        };
        let port = match o.get("port") {
            None | Some(Value::Null) => match tls {
                TlsMode::StartTls => 587,
                TlsMode::Implicit => 465,
            },
            Some(p) => p
                .as_u64()
                .or_else(|| p.as_str().and_then(|s| s.parse().ok()))
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or("option \"port\": 1 to 65535")?,
        };
        let from = s("from")?.ok_or("option \"from\" is required")?;
        if !valid_address(from) {
            return Err("option \"from\": an address such as alerts@example.org".into());
        }
        let to: Vec<String> = match o.get("to") {
            Some(Value::String(a)) => a.split(',').map(|x| x.trim().to_owned()).collect(),
            Some(Value::Array(list)) => list
                .iter()
                .map(|x| x.as_str().map(str::to_owned))
                .collect::<Option<_>>()
                .ok_or("option \"to\": a list of addresses")?,
            _ => return Err("option \"to\" is required".into()),
        };
        if to.is_empty() || to.len() > MAX_RECIPIENTS {
            return Err(format!("option \"to\": 1 to {MAX_RECIPIENTS} addresses"));
        }
        if let Some(bad) = to.iter().position(|a| !valid_address(a)) {
            return Err(format!("option \"to\": address {} is not valid", bad + 1));
        }
        let username = match s("username")? {
            Some(u) => {
                if u.len() > 255 || u.chars().any(|c| c.is_control()) {
                    return Err(
                        "option \"username\": at most 255 bytes, no control characters".into(),
                    );
                }
                Some(u.to_owned())
            }
            None => None,
        };
        let helo = match s("helo")? {
            Some(h) if valid_host(h) => h.to_ascii_lowercase(),
            Some(_) => return Err("option \"helo\": a host name".into()),
            None => "localhost".into(),
        };
        Ok(Self {
            host,
            port,
            tls,
            from: from.to_owned(),
            to,
            username,
            helo,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_forms() {
        let c = Config::parse(
            r#"{"host":"SMTP.example.org","from":"a@example.org","to":"b@example.org, c@x.y"}"#,
        )
        .unwrap();
        assert_eq!(c.host, "smtp.example.org");
        assert_eq!((c.port, c.tls), (587, TlsMode::StartTls));
        assert_eq!(c.to, ["b@example.org", "c@x.y"]);
        assert_eq!(c.helo, "localhost");
        let c = Config::parse(
            r#"{"host":"h","from":"a@h","to":["b@h"],"tls":"implicit","username":"u","port":"2465"}"#,
        )
        .unwrap();
        assert_eq!(
            (c.port, c.tls, c.username.as_deref()),
            (2465, TlsMode::Implicit, Some("u"))
        );
    }

    #[test]
    fn injection_is_refused() {
        for bad in [
            r#"{"host":"h","from":"a@h\r\nBcc: x@evil","to":"b@h"}"#,
            r#"{"host":"h","from":"a@h","to":"b@h>\r\nRCPT TO:<x@evil"}"#,
            r#"{"host":"h","from":"a@h","to":"Name <b@h>"}"#,
            r#"{"host":"h","from":"\"q\"@h","to":"b@h"}"#,
            r#"{"host":"h\r\nx","from":"a@h","to":"b@h"}"#,
            r#"{"host":"h","from":"a@h","to":"b@h","username":"u\r\nRSET"}"#,
            r#"{"host":"h","from":"a@h","to":"b@h","helo":"x y"}"#,
            r#"{"host":"h","from":"a@h","to":"b@h","tls":"none"}"#,
            r#"{"host":"h","from":"a@h","to":"b@h","port":0}"#,
            r#"{"host":"h","from":"a@h","to":[]}"#,
            r#"{"host":"h","from":"a@h","to":"b@h","bcc":"x@h"}"#,
            r#"{"host":"h","from":"a@h"}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let many: Vec<String> = (0..11).map(|i| format!("u{i}@h")).collect();
        let j = serde_json::json!({"host":"h","from":"a@h","to":many}).to_string();
        assert!(Config::parse(&j).is_err());
    }
}
