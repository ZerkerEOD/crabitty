//! The URLs the registry client builds, follows and refuses.
//!
//! Deliberately narrow (the inputs are attacker-controlled: the registry
//! names artefact URLs and redirect targets): ASCII only, no user info, no
//! query, no fragment, no `.` or `..` path segments (also not
//! percent-encoded), lower-case host, and only the `https`, `http` and
//! `file` schemes. Whether `http` is usable is the transport's decision
//! (loopback only); `file` is for local-directory registries.

use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;

/// Longest URL accepted.
pub const MAX_URL: usize = 2048;

/// A URL scheme the client knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scheme {
    /// `https`.
    Https,
    /// `http` (loopback only, decided by the transport).
    Http,
    /// `file` (a local directory registry).
    File,
}

impl Scheme {
    fn as_str(self) -> &'static str {
        match self {
            Self::Https => "https",
            Self::Http => "http",
            Self::File => "file",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Https => 443,
            Self::Http => 80,
            Self::File => 0,
        }
    }
}

/// A checked URL.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Url {
    scheme: Scheme,
    /// Lower case; IPv6 literals keep their brackets. Empty for `file`.
    host: String,
    port: Option<u16>,
    /// Starts with `/`.
    path: String,
}

/// Why a URL was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlError(pub String);

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UrlError {}

fn err<T>(m: impl Into<String>) -> Result<T, UrlError> {
    Err(UrlError(m.into()))
}

/// Shows at most 80 bytes of untrusted text in an error.
pub(crate) fn clip(s: &str) -> String {
    let mut end = s.len().min(80);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out: String = s[..end]
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if end < s.len() {
        out.push('…');
    }
    out
}

fn path_char_ok(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@%".contains(&b)
}

/// Checks a path (starting with `/` or relative): allowed characters,
/// well-formed percent escapes that never encode `.`, `/` or `\`, no `.`
/// or `..` segments, no empty segments except a trailing slash.
fn check_path(p: &str, absolute: bool) -> Result<(), UrlError> {
    if absolute != p.starts_with('/') {
        return err(format!("bad path {:?}", clip(p)));
    }
    let bytes = p.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if !path_char_ok(b) {
            return err(format!("character {:?} not allowed in a path", b as char));
        }
        if b == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok());
            let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) else {
                return err("malformed percent escape");
            };
            if matches!(v, b'.' | b'/' | b'\\') || v < 0x20 || v == 0x7f {
                return err("percent escape of a separator or control character");
            }
        }
    }
    let body = p.strip_prefix('/').unwrap_or(p);
    let segs: Vec<&str> = body.split('/').collect();
    for (i, s) in segs.iter().enumerate() {
        if *s == "." || *s == ".." {
            return err("`.` or `..` in a path");
        }
        if s.is_empty() && i + 1 != segs.len() {
            return err("empty path segment");
        }
    }
    Ok(())
}

fn check_host(h: &str) -> Result<String, UrlError> {
    if let Some(v6) = h.strip_prefix('[') {
        let Some(inner) = v6.strip_suffix(']') else {
            return err("bad IPv6 literal");
        };
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return err("bad IPv6 literal");
        }
        return Ok(h.to_ascii_lowercase());
    }
    if h.is_empty()
        || h.len() > 253
        || !h
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        || h.starts_with('.')
        || h.starts_with('-')
        || h.contains("..")
    {
        return err(format!("bad host {:?}", clip(h)));
    }
    Ok(h.to_ascii_lowercase())
}

impl Url {
    /// Parses an absolute URL.
    pub fn parse(s: &str) -> Result<Self, UrlError> {
        if s.len() > MAX_URL {
            return err("URL too long");
        }
        if !s.bytes().all(|b| b.is_ascii_graphic()) {
            return err("URL with spaces, controls or non-ASCII characters");
        }
        if s.contains('\\') || s.contains('?') || s.contains('#') {
            return err("URL with a backslash, query or fragment");
        }
        let (scheme, rest) = s
            .split_once("://")
            .ok_or_else(|| UrlError(format!("not an absolute URL: {:?}", clip(s))))?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "https" => Scheme::Https,
            "http" => Scheme::Http,
            "file" => Scheme::File,
            other => return err(format!("scheme {:?} not allowed", clip(other))),
        };
        if scheme == Scheme::File {
            // file:///abs/path (empty authority only).
            check_path(rest, true)?;
            return Ok(Self {
                scheme,
                host: String::new(),
                port: None,
                path: rest.to_owned(),
            });
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.contains('@') {
            return err("user information in a URL");
        }
        let (host, port) = match authority.rfind(':') {
            Some(i) if !authority[i..].contains(']') => {
                let p = &authority[i + 1..];
                if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return err("bad port");
                }
                let n: u32 = p.parse().map_err(|_| UrlError("bad port".into()))?;
                if n == 0 || n > 65535 {
                    return err("bad port");
                }
                (&authority[..i], Some(n as u16))
            }
            _ => (authority, None),
        };
        let host = check_host(host)?;
        check_path(path, true)?;
        let port = port.filter(|p| *p != scheme.default_port());
        Ok(Self {
            scheme,
            host,
            port,
            path: path.to_owned(),
        })
    }

    /// The scheme.
    pub fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// The host (lower case; IPv6 in brackets; empty for `file`).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The port, explicit or the scheme's default.
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(self.scheme.default_port())
    }

    /// `host` or `host:port` when the port is not the default.
    pub fn authority(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{p}", self.host),
            None => self.host.clone(),
        }
    }

    /// The path, starting with `/`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Same scheme, host and port.
    pub fn same_origin(&self, other: &Self) -> bool {
        self.scheme == other.scheme && self.host == other.host && self.port() == other.port()
    }

    /// Whether the host is a loopback literal or `localhost`.
    pub fn is_loopback_host(&self) -> bool {
        if self.host == "localhost" {
            return true;
        }
        let h = self.host.trim_start_matches('[').trim_end_matches(']');
        h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// This URL with a trailing `/` (a directory base).
    pub fn as_dir(&self) -> Self {
        let mut u = self.clone();
        if !u.path.ends_with('/') {
            u.path.push('/');
        }
        u
    }

    /// Joins a relative path (no scheme, no leading `/`, no `.` or `..`)
    /// below this URL taken as a directory.
    pub fn join(&self, rel: &str) -> Result<Self, UrlError> {
        if rel.len() > MAX_URL
            || rel.is_empty()
            || !rel.bytes().all(|b| b.is_ascii_graphic())
            || rel.contains("://")
            || rel.contains('\\')
            || rel.contains('?')
            || rel.contains('#')
        {
            return err(format!("bad relative URL {:?}", clip(rel)));
        }
        check_path(rel, false)?;
        let mut u = self.as_dir();
        u.path.push_str(rel);
        Ok(u)
    }

    /// Resolves a redirect `Location` against this URL: an absolute URL,
    /// an absolute path, or a path relative to this URL's directory.
    /// Scheme-relative (`//host/...`) targets are refused.
    pub fn resolve(&self, location: &str) -> Result<Self, UrlError> {
        if location.contains("://") {
            return Self::parse(location);
        }
        if location.starts_with("//") {
            return err("scheme-relative redirect");
        }
        if location.starts_with('/') {
            if location.len() > MAX_URL
                || !location.bytes().all(|b| b.is_ascii_graphic())
                || location.contains('?')
                || location.contains('#')
            {
                return err("bad redirect target");
            }
            check_path(location, true)?;
            let mut u = self.clone();
            u.path = location.to_owned();
            return Ok(u);
        }
        let dir = match self.path.rfind('/') {
            Some(i) => &self.path[..=i],
            None => "/",
        };
        let mut base = self.clone();
        base.path = dir.to_owned();
        base.join(location)
    }

    /// The local path of a `file` URL (percent escapes decoded; they
    /// never encode a separator, a dot or a control character).
    pub fn to_file_path(&self) -> Option<PathBuf> {
        if self.scheme != Scheme::File {
            return None;
        }
        let raw = self.path.as_bytes();
        let mut bytes = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'%' {
                let h = std::str::from_utf8(raw.get(i + 1..i + 3)?).ok()?;
                bytes.push(u8::from_str_radix(h, 16).ok()?);
                i += 3;
            } else {
                bytes.push(raw[i]);
                i += 1;
            }
        }
        let decoded = String::from_utf8(bytes).ok()?;
        let p = &decoded;
        // `/C:/dir` on Windows.
        let b = p.as_bytes();
        if cfg!(windows)
            && b.len() >= 3
            && b[0] == b'/'
            && b[1].is_ascii_alphabetic()
            && b[2] == b':'
        {
            return Some(PathBuf::from(&p[1..]));
        }
        Some(PathBuf::from(p))
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.scheme {
            Scheme::File => write!(f, "file://{}", self.path),
            s => write!(f, "{}://{}{}", s.as_str(), self.authority(), self.path),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_refuses() {
        let u = Url::parse("HTTPS://Reg.Example.org:443/a/b").unwrap();
        assert_eq!(u.to_string(), "https://reg.example.org/a/b");
        assert_eq!(u.port(), 443);
        let u = Url::parse("https://[::1]:8443").unwrap();
        assert_eq!(u.to_string(), "https://[::1]:8443/");
        assert!(u.is_loopback_host());
        assert!(
            Url::parse("http://127.0.0.1:9/x")
                .unwrap()
                .is_loopback_host()
        );
        for bad in [
            "ftp://x.org/",
            "https://user:pw@x.org/",
            "https://x.org/a?b=1",
            "https://x.org/a#f",
            "https://x.org/../etc",
            "https://x.org/a/%2e%2e/b",
            "https://x.org/a/%2Fb",
            "https://x.org/a//b",
            "https://x.org:0/",
            "https://x.org:99999/",
            "https://x .org/",
            "https://x.org/\u{202e}",
            "https://-x.org/",
            "https://x..org/",
            "https://[zz]/",
            "x.org/a",
            "https://x.org/a\\b",
            "file://host/x",
            "file:///a/%2e%2e/b",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn joins_and_resolves() {
        let base = Url::parse("https://r.example/reg").unwrap();
        assert_eq!(
            base.join("v1/index.json").unwrap().to_string(),
            "https://r.example/reg/v1/index.json"
        );
        for bad in [
            "/abs",
            "../x",
            "a/../b",
            "https://e/x",
            "a?b",
            "",
            "a//b",
            "./a",
        ] {
            assert!(base.join(bad).is_err(), "{bad}");
        }
        let at = Url::parse("https://r.example/v1/index.json").unwrap();
        assert_eq!(
            at.resolve("/x/y").unwrap().to_string(),
            "https://r.example/x/y"
        );
        assert_eq!(
            at.resolve("other.json").unwrap().to_string(),
            "https://r.example/v1/other.json"
        );
        assert_eq!(
            at.resolve("https://cdn.example/a").unwrap().host(),
            "cdn.example"
        );
        assert!(at.resolve("//cdn.example/a").is_err());
        assert!(at.resolve("../up").is_err());
        assert!(
            Url::parse("https://a.example/")
                .unwrap()
                .same_origin(&Url::parse("https://A.example:443/x").unwrap())
        );
        assert!(
            !Url::parse("https://a.example/")
                .unwrap()
                .same_origin(&Url::parse("http://a.example/").unwrap())
        );
    }

    #[test]
    fn file_urls() {
        let u = Url::parse("file:///srv/reg").unwrap();
        assert_eq!(
            u.join("v1/index.json").unwrap().path(),
            "/srv/reg/v1/index.json"
        );
        assert!(u.join("a%2fb").is_err());
        assert!(u.to_file_path().is_some());
        let spaced = Url::parse("file:///srv/my%20registry").unwrap();
        assert_eq!(
            spaced.to_file_path().unwrap(),
            PathBuf::from("/srv/my registry")
        );
    }
}
