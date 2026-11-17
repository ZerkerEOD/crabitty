//! Requests and responses as the kinds build and read them, the
//! [`Fetch`] seam that sends them, and [`Secret`].

use std::fmt;

/// A channel secret (token, webhook URL, signing key). It is never
/// printed: `Debug` and `Display` show a placeholder, and the plugin
/// scrubs the value from every message it returns
/// ([`crate::kinds::deliver`]).
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for building one request.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// One HTTP request. Its URL and headers may carry the secret (Slack,
/// Discord and Telegram put the token in the URL; others an
/// `Authorization` header), so `Debug` shows the method, the origin and
/// the header names only.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// `GET`, `POST`, `PUT`.
    pub method: &'static str,
    /// The full URL (`https://...`).
    pub url: String,
    /// Headers (names as the service documents them).
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

impl Request {
    /// A request with a JSON body.
    pub fn json(method: &'static str, url: String, body: &serde_json::Value) -> Self {
        Self {
            method,
            url,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_string().into_bytes(),
        }
    }

    /// Adds a header.
    #[must_use]
    pub fn header(mut self, k: &str, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }

    /// The first header named `name` (ASCII case-insensitive).
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let origin = crate::options::Url::parse(&self.url)
            .map(|u| u.origin())
            .unwrap_or_else(|_| "<invalid url>".into());
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("origin", &origin)
            .field(
                "headers",
                &self.headers.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            )
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// One HTTP response (untrusted).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
}

impl Response {
    /// The body as JSON, if it is.
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }

    /// The first header named `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Why a request was not answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchError {
    /// Worth trying again later (network, timeout, rate limit).
    pub retryable: bool,
    /// What happened, without the URL (it may hold the secret).
    pub message: String,
}

/// Sends a request: the host's `net.fetch` broker in the component, a
/// loopback client in the tests.
pub trait Fetch {
    /// Sends `request` and waits for the answer.
    fn fetch(&mut self, request: &Request) -> Result<Response, FetchError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_secrets() {
        let s = Secret::new("tok-123456");
        assert!(!format!("{s:?} {s}").contains("tok-123456"));
        let r = Request::json(
            "POST",
            "https://api.telegram.org/bottok-123456/sendMessage".into(),
            &serde_json::json!({}),
        )
        .header("Authorization", "Bearer tok-123456");
        let d = format!("{r:?}");
        assert!(!d.contains("tok-123456"), "{d}");
        assert!(d.contains("https://api.telegram.org"), "{d}");
    }
}
