//! The bundled e-mail channel (remote-sessions spec 14.2): kind `email`,
//! a service-tier plugin. The host's broker connects the SMTP server
//! (`net-connect.connect`, capability `net.connect:<host>:<port>`) and
//! passes the socket; the plugin speaks SMTP submission over it with its
//! own TLS stack (rustls with ring, the Mozilla roots) inside its sandbox.
//!
//! - [`options`]: the channel's options (`validate`).
//! - [`message`]: the RFC 5322 message: headers that event text or
//!   options can never break, a text part and an escaped HTML part.
//! - [`smtp`]: the SMTP client (RFC 5321) with STARTTLS (RFC 3207),
//!   implicit TLS (RFC 8314) and AUTH PLAIN (RFC 4954, RFC 4616).
//! - [`tls`]: the TLS client configuration (Unix only, as `net.connect`).
//! - [`service`]: the RPC side (`notify-channel.validate` and `deliver`).
//!
//! The password arrives only in the `deliver` call (`delivery.secret`); it
//! is never stored, logged or returned, never sent before TLS is up, and
//! the AUTH line holding it is wiped after use.

pub mod b64;
pub mod message;
pub mod options;
pub mod service;
pub mod smtp;
#[cfg(unix)]
pub mod tls;

/// This plugin's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The one channel kind.
pub const KIND: &str = "email";
