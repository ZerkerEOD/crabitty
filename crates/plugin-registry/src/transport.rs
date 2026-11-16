//! The transport seam: how the client gets bytes.
//!
//! [`Transport`] is injected. The tool uses
//! [`HttpsTransport`](crate::http::HttpsTransport) for `https://` registries
//! and [`FileTransport`](crate::file::FileTransport) for `file://` ones;
//! tests use a local server or a map.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Cache validators of a response, sent back as `If-None-Match` and
/// `If-Modified-Since` on the next request (RFC 9110 section 13.1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Validators {
    /// `ETag`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// `Last-Modified`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
}

impl Validators {
    /// Whether either validator is present.
    pub fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }

    /// Keeps a validator only when it is short visible ASCII (they are
    /// echoed back in a request header).
    pub fn sanitised(self) -> Self {
        let ok = |v: &String| v.len() <= 256 && v.bytes().all(|b| (0x20..0x7f).contains(&b));
        Self {
            etag: self.etag.filter(ok),
            last_modified: self.last_modified.filter(ok),
        }
    }
}

/// The result of a conditional fetch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetched {
    /// The resource, with its validators.
    Body {
        /// The bytes (at most the limit asked for).
        bytes: Vec<u8>,
        /// Its validators, for the next conditional request.
        validators: Validators,
    },
    /// `304 Not Modified`: the cached copy is current.
    NotModified,
}

/// What kind of transport failure happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The URL is malformed or not allowed (scheme, user info, host).
    InvalidUrl,
    /// Refused by policy: plain HTTP to a non-loopback host, a redirect
    /// to another origin or to `http`, an address the policy forbids.
    Refused,
    /// `404 Not Found` (or a missing file).
    NotFound,
    /// Another non-success status.
    Status(u16),
    /// The body is larger than the limit.
    TooLarge,
    /// The deadline passed.
    Timeout,
    /// TLS failed (untrusted certificate, wrong host name, handshake).
    Tls,
    /// The connection could not be made.
    Connect,
    /// Malformed HTTP (bad `Content-Length`, truncated body, bad headers).
    Protocol,
    /// Too many redirects, or a redirect loop.
    TooManyRedirects,
    /// Anything else (local I/O).
    Other,
}

/// A transport failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    /// Classification.
    pub kind: ErrorKind,
    /// For the user.
    pub message: String,
}

impl TransportError {
    /// A new error.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

/// Fetches bytes. The tool supplies the HTTPS transport (platform TLS and
/// trust store, ADR 0108 amendment "Registry transport") or the
/// local-directory transport; tests supply a local server or a map.
pub trait Transport {
    /// `GET url`, at most `limit` bytes, or an error message.
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String>;

    /// `GET url` with cache validators; at most `limit` bytes. Redirects
    /// are followed only within the URL's origin. The default makes an
    /// unconditional [`get`](Self::get).
    fn fetch(
        &self,
        url: &str,
        limit: usize,
        validators: &Validators,
    ) -> Result<Fetched, TransportError> {
        let _ = validators;
        self.get(url, limit)
            .map(|bytes| Fetched::Body {
                bytes,
                validators: Validators::default(),
            })
            .map_err(|m| TransportError::new(ErrorKind::Other, m))
    }
}

impl<T: Transport + ?Sized> Transport for &T {
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String> {
        (**self).get(url, limit)
    }
    fn fetch(
        &self,
        url: &str,
        limit: usize,
        validators: &Validators,
    ) -> Result<Fetched, TransportError> {
        (**self).fetch(url, limit, validators)
    }
}

impl<T: Transport + ?Sized> Transport for Box<T> {
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String> {
        (**self).get(url, limit)
    }
    fn fetch(
        &self,
        url: &str,
        limit: usize,
        validators: &Validators,
    ) -> Result<Fetched, TransportError> {
        (**self).fetch(url, limit, validators)
    }
}

/// A transport that fails every request. The client holds this when no
/// registry is configured, and tests use it to prove that nothing is
/// requested.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoTransport;

impl Transport for NoTransport {
    fn get(&self, _url: &str, _limit: usize) -> Result<Vec<u8>, String> {
        Err("no plugin registry is configured".into())
    }
}
