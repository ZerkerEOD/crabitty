//! `ntfy`: publish to a topic of ntfy.sh or a self-hosted ntfy server.
//!
//! Follows "Publishing" of the ntfy documentation,
//! <https://docs.ntfy.sh/publish/>, sections "Publish as JSON" (a `POST`
//! to the server's root URL with a JSON object: `topic`, `message`,
//! `title`, `priority` 1 to 5) and "Access tokens" (`Authorization:
//! Bearer <token>`); the answer is the published message as JSON with its
//! `id`. Topic names: "Topic names" in the same document, letters,
//! digits, `_` and `-`, at most 64. Written from memory of that page
//! without network access (2026-11-17): Unverified until checked against
//! the page.
//!
//! Options: `topic` (required), `server` (default `https://ntfy.sh`),
//! `priority` (1 to 5). Secret: an access token (optional).
//! Markdown stays off (the JSON field `markdown` is not sent), so the
//! text is shown as plain text; links in it are broken
//! ([`text::plain`]).

use super::{Delivered, Failure, Message, status_failure, token, url_option};
use crate::http::{Request, Response, Secret};
use crate::options::{Options, Url};
use crate::text;

/// A channel's checked options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The server.
    pub server: Url,
    /// The topic.
    pub topic: String,
    /// 1 (min) to 5 (max); `None`: the server's default (3).
    pub priority: Option<i64>,
}

impl Config {
    /// Checks the options.
    pub fn from_options(o: &Options) -> Result<Self, String> {
        o.only(&["topic", "server", "priority"])?;
        let topic = o.required_str("topic")?;
        if topic.len() > 64
            || !topic
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("option \"topic\": letters, digits, _ and - only, at most 64".into());
        }
        Ok(Self {
            server: url_option(o, "server", Some("https://ntfy.sh"))?,
            topic: topic.to_owned(),
            priority: o.int("priority", 1, 5)?,
        })
    }
}

/// The request ("Publish as JSON").
pub fn request(c: &Config, m: &Message, secret: Option<&Secret>) -> Result<Request, Failure> {
    let mut body = serde_json::json!({
        "topic": c.topic,
        "title": text::plain(&m.title, 250),
        "message": text::plain(&m.body, 4096),
    });
    if let Some(p) = c.priority {
        body["priority"] = p.into();
    }
    let mut r = Request::json("POST", c.server.join("/"), &body);
    if let Some(s) = secret {
        r = r.header(
            "Authorization",
            format!("Bearer {}", token(s, "access token")?),
        );
    }
    Ok(r)
}

/// Reads the answer: 200 with the message's `id`.
pub fn outcome(r: &Response) -> Result<Delivered, Failure> {
    let json = r.json();
    if (200..300).contains(&r.status) {
        let id = json
            .as_ref()
            .and_then(|j| j.get("id"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        return Ok(Delivered { receipt: id });
    }
    // Errors: {"code":40301,"http":403,"error":"forbidden",...}.
    let reason = json
        .as_ref()
        .and_then(|j| j.get("error"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Err(status_failure(r.status, reason))
}
