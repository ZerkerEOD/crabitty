//! Bundled notification channel kinds (remote-sessions spec 14.1, 14.2):
//! `ntfy`, `gotify`, `pushover`, `matrix`, `discord`, `slack`, `telegram`
//! and the signed generic `webhook`.
//!
//! The plugin is a component exporting the WIT interface `notify-channel`
//! ([`component`]). Everything it decides is in this library, free of the
//! host, so the tests run on the build machine:
//!
//! - [`kinds`]: one module per kind. Each builds the request its service's
//!   public documentation describes (cited in the module, with the access
//!   date) in exactly one function, and reads the answer in another.
//! - [`text`]: escaping for each target format; untrusted event text is
//!   never rendered as markup or links.
//! - [`sign`]: the webhook signature (HMAC-SHA256, RFC 2104).
//! - [`http`]: the request and response values, the [`http::Fetch`] seam
//!   (the host's broker in the component, a loopback client in tests) and
//!   [`http::Secret`], which never shows its value.
//! - [`options`]: the channel's `[notify.channel.options]` and URLs.
//!
//! Secrets arrive only in the `deliver` call (`delivery.secret`); the
//! plugin never stores, logs or returns them, and scrubs them from every
//! message it hands back.
//!
//! `unsafe` stays denied (workspace lint); the one exception is the
//! generated export glue of the WebAssembly build, see [`component`].

pub mod component;
pub mod http;
pub mod kinds;
pub mod options;
pub mod sign;
pub mod text;

pub use kinds::{Delivered, Delivery, Failure, KINDS, deliver, endpoint_host, validate};
