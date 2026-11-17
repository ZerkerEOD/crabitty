//! A channel's `[notify.channel.options]` (a JSON object from the core)
//! and the URLs the kinds accept. Options are the user's configuration,
//! but are still checked strictly: unknown keys are refused (a typo must
//! not silently drop a setting), URLs have no user information, fragment,
//! whitespace or control characters.

use serde_json::{Map, Value};

/// Parsed options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options(Map<String, Value>);

/// Most bytes of the options JSON.
pub const MAX_OPTIONS_JSON: usize = 16 * 1024;

impl Options {
    /// Parses the options JSON (an object; empty text is `{}`).
    pub fn parse(json: &str) -> Result<Self, String> {
        if json.trim().is_empty() {
            return Ok(Self::default());
        }
        if json.len() > MAX_OPTIONS_JSON {
            return Err("the options are too long".into());
        }
        match serde_json::from_str::<Value>(json) {
            Ok(Value::Object(m)) => Ok(Self(m)),
            Ok(_) => Err("the options must be a table".into()),
            Err(_) => Err("the options are not valid JSON".into()),
        }
    }

    /// Refuses keys outside `allowed`.
    pub fn only(&self, allowed: &[&str]) -> Result<(), String> {
        for k in self.0.keys() {
            if !allowed.contains(&k.as_str()) {
                return Err(format!(
                    "unknown option {:?} (known: {})",
                    crate::text::one_line(k, 40),
                    allowed.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// A string option (absent: `None`; another type: an error).
    pub fn str(&self, key: &str) -> Result<Option<&str>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(format!("option {key:?} must be a string")),
        }
    }

    /// A required string option.
    pub fn required_str(&self, key: &str) -> Result<&str, String> {
        self.str(key)?
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("option {key:?} is required"))
    }

    /// An integer option within `min..=max` (a number or a string of one).
    pub fn int(&self, key: &str, min: i64, max: i64) -> Result<Option<i64>, String> {
        let v = match self.0.get(key) {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            Some(_) => None,
        };
        match v {
            Some(v) if (min..=max).contains(&v) => Ok(Some(v)),
            _ => Err(format!(
                "option {key:?} must be an integer from {min} to {max}"
            )),
        }
    }

    /// The raw value.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }
}

/// An absolute `http(s)` URL, parsed only as far as the kinds need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    /// `https` or `http`.
    pub scheme: String,
    /// Host, lower case (an IPv6 address without brackets).
    pub host: String,
    /// Port (default for the scheme when absent).
    pub port: u16,
    /// Path and query, starting with `/`.
    pub path: String,
}

impl Url {
    /// Parses `https://host[:port][/path][?query]`. Refuses user
    /// information, fragments, whitespace, control characters and
    /// backslashes. `http` is accepted here; the host's broker allows it
    /// only to an address its pattern names literally.
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.len() > 2048 {
            return Err("the URL is too long".into());
        }
        if s.chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\' || !c.is_ascii())
        {
            return Err("the URL has spaces, controls or non-ASCII characters".into());
        }
        let (scheme, rest) = s.split_once("://").ok_or("the URL needs https://")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "https" && scheme != "http" {
            return Err("the URL must start with https://".into());
        }
        if rest.contains('#') {
            return Err("the URL may not have a fragment".into());
        }
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_owned()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_owned()),
        };
        if authority.contains('@') {
            return Err("the URL may not contain a user name or password".into());
        }
        let default_port = if scheme == "https" { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or("bad IPv6 address in the URL")?;
            if h.parse::<std::net::Ipv6Addr>().is_err() {
                return Err("bad IPv6 address in the URL".into());
            }
            let port = match after {
                "" => default_port,
                p => parse_port(p.strip_prefix(':').ok_or("bad port in the URL")?)?,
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
                return Err("bad host name in the URL".into());
            }
            (h.to_ascii_lowercase(), port)
        };
        Ok(Self {
            scheme,
            host,
            port,
            path,
        })
    }

    /// `scheme://host[:port]` (the port only when not the default).
    pub fn origin(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default = if self.scheme == "https" { 443 } else { 80 };
        if self.port == default {
            format!("{}://{host}", self.scheme)
        } else {
            format!("{}://{host}:{}", self.scheme, self.port)
        }
    }

    /// The origin followed by `path`, joined to this URL's path without a
    /// doubled slash (`https://h/base` + `/x` = `https://h/base/x`). The
    /// query of this URL is dropped.
    pub fn join(&self, path: &str) -> String {
        let base = self.path.split('?').next().unwrap_or("/");
        let base = base.trim_end_matches('/');
        format!("{}{base}{path}", self.origin())
    }
}

fn parse_port(p: &str) -> Result<u16, String> {
    match p.parse::<u16>() {
        Ok(n) if n > 0 && p.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
        _ => Err("bad port in the URL".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_types_and_unknown_keys() {
        let o = Options::parse(r#"{"topic":"a","priority":"4","n":7,"b":true}"#).unwrap();
        assert_eq!(o.required_str("topic").unwrap(), "a");
        assert_eq!(o.int("priority", 1, 5).unwrap(), Some(4));
        assert!(o.int("n", 1, 5).is_err());
        assert!(o.str("b").is_err());
        assert!(o.required_str("missing").is_err());
        assert!(o.only(&["topic", "priority", "n"]).is_err());
        assert!(o.only(&["topic", "priority", "n", "b"]).is_ok());
        assert_eq!(Options::parse("").unwrap(), Options::default());
        assert!(Options::parse("[1]").is_err());
        assert!(Options::parse("{").is_err());
    }

    #[test]
    fn urls() {
        let u = Url::parse("https://Ntfy.Example.org:8443/base/?x=1").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("ntfy.example.org", 8443, "/base/?x=1")
        );
        assert_eq!(u.join("/v1"), "https://ntfy.example.org:8443/base/v1");
        let u = Url::parse("http://[::1]:8080").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 8080));
        assert_eq!(u.origin(), "http://[::1]:8080");
        assert_eq!(Url::parse("https://h?q").unwrap().path, "/?q");
        for bad in [
            "ftp://h/",
            "https://user:pw@h/",
            "https://h/#f",
            "https://h /",
            "https://h/\r\nX: y",
            "https://h:0/",
            "https://h:99999/",
            "https://-h/",
            "https:///x",
            "h/x",
            "https://h\\@evil/",
            "https://[zz]/",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }
}
