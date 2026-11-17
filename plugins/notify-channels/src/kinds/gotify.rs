//! `gotify`: a message to a self-hosted Gotify server.
//!
//! Follows the Gotify documentation "Push messages",
//! <https://gotify.net/docs/pushmsg> (a `POST` to `/message` with the
//! application token in the `X-Gotify-Key` header and a JSON body with
//! `title`, `message` and `priority`), the REST API description
//! <https://gotify.net/api-docs> (`createMessage`: the answer is the
//! created message with its numeric `id`; errors are
//! `{"error", "errorCode", "errorDescription"}`) and "Message Extras",
//! <https://gotify.net/docs/msgextras> (`client::display` with
//! `contentType` `text/plain`, so clients never render the text as
//! Markdown). Written from memory of those pages without network access
//! (2026-11-17): Unverified until checked against them.
//!
//! Options: `server` (required), `priority` (0 to 10). Secret: the
//! application token (required).

use super::{Delivered, Failure, Message, need_secret, status_failure, token, url_option};
use crate::http::{Request, Response, Secret};
use crate::options::{Options, Url};
use crate::text;

/// A channel's checked options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The server.
    pub server: Url,
    /// 0 to 10; `None`: the application's default.
    pub priority: Option<i64>,
}

impl Config {
    /// Checks the options.
    pub fn from_options(o: &Options) -> Result<Self, String> {
        o.only(&["server", "priority"])?;
        Ok(Self {
            server: url_option(o, "server", None)?,
            priority: o.int("priority", 0, 10)?,
        })
    }
}

/// The request (`POST /message`).
pub fn request(c: &Config, m: &Message, secret: Option<&Secret>) -> Result<Request, Failure> {
    let key = token(
        need_secret(secret, "application token")?,
        "application token",
    )?;
    let mut body = serde_json::json!({
        "title": text::plain(&m.title, 250),
        "message": text::plain(&m.body, 4096),
        "extras": { "client::display": { "contentType": "text/plain" } },
    });
    if let Some(p) = c.priority {
        body["priority"] = p.into();
    }
    Ok(Request::json("POST", c.server.join("/message"), &body).header("X-Gotify-Key", key))
}

/// Reads the answer: 200 with the message's numeric `id`.
pub fn outcome(r: &Response) -> Result<Delivered, Failure> {
    let json = r.json();
    if (200..300).contains(&r.status) {
        let id = json
            .as_ref()
            .and_then(|j| j.get("id"))
            .and_then(serde_json::Value::as_u64)
            .map(|n| n.to_string());
        return Ok(Delivered { receipt: id });
    }
    let reason = json
        .as_ref()
        .and_then(|j| j.get("errorDescription").or_else(|| j.get("error")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Err(status_failure(r.status, reason))
}
