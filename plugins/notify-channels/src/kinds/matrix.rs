//! `matrix`: a message in a Matrix room, sent with an access token.
//!
//! Follows the Matrix Client-Server API specification (v1.11),
//! <https://spec.matrix.org/v1.11/client-server-api/>:
//! - "PUT /_matrix/client/v3/rooms/{roomId}/send/{eventType}/{txnId}"
//!   (section "Sending events to a room"): the room id percent-encoded in
//!   the path, the access token as `Authorization: Bearer`; the answer is
//!   `{"event_id": "$..."}`. The transaction id makes a retry idempotent
//!   for the same access token, so it is derived from the event id and
//!   the channel name (the same on every attempt).
//! - `m.notice` ("m.notice" under "Instant Messaging"): the message type
//!   for automated messages, which bots must not answer.
//! - `format` `org.matrix.custom.html` with `formatted_body`: the text
//!   inside `<pre><code>`, escaped, so clients render no markup or links
//!   from it; `body` carries the plain text.
//! - Errors: `{"errcode", "error"}`; `M_LIMIT_EXCEEDED` (429) is retried.
//!
//! Written from memory of the specification without network access
//! (2026-11-17): Unverified until checked against it.
//!
//! Options: `homeserver` (required, the client-server API's base URL),
//! `room` (required, a room id `!opaque:server`; aliases are not resolved).
//! Secret: the access token (required).

use super::{Delivered, Failure, Message, need_secret, status_failure, token, url_option};
use crate::http::{Request, Response, Secret};
use crate::options::{Options, Url};
use crate::text;

/// A channel's checked options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The homeserver's client-server API base URL.
    pub homeserver: Url,
    /// The room id.
    pub room: String,
}

impl Config {
    /// Checks the options.
    pub fn from_options(o: &Options) -> Result<Self, String> {
        o.only(&["homeserver", "room"])?;
        let room = o.required_str("room")?;
        let ok = room.starts_with('!')
            && room.len() <= 255
            && room[1..]
                .split_once(':')
                .is_some_and(|(l, s)| !l.is_empty() && !s.is_empty())
            && room.bytes().all(|b| (0x21..=0x7e).contains(&b));
        if !ok {
            return Err(
                "option \"room\": a room id such as !abc:example.org (not an alias)".into(),
            );
        }
        Ok(Self {
            homeserver: url_option(o, "homeserver", None)?,
            room: room.to_owned(),
        })
    }
}

/// The transaction id: 32 hex digits of SHA-256 over the event id and
/// the channel name, so every attempt of one delivery uses the same one.
pub fn txn_id(event_id: &str, channel: &str) -> String {
    let mut m = Vec::with_capacity(event_id.len() + channel.len() + 1);
    m.extend_from_slice(event_id.as_bytes());
    m.push(0);
    m.extend_from_slice(channel.as_bytes());
    text::hex(&crate::sign::sha256(&m)[..16])
}

/// The request (`PUT .../send/m.room.message/{txnId}`).
pub fn request(
    c: &Config,
    m: &Message,
    secret: Option<&Secret>,
    event_id: &str,
    channel: &str,
) -> Result<Request, Failure> {
    let access = token(need_secret(secret, "access token")?, "access token")?;
    let url = c.homeserver.join(&format!(
        "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
        text::percent_encode(&c.room),
        txn_id(event_id, channel)
    ));
    let body = serde_json::json!({
        "msgtype": "m.notice",
        // The plain fallback, for clients that ignore `formatted_body`:
        // links broken as for every plain-text kind.
        "body": text::plain(&m.body, 16 * 1024),
        "format": "org.matrix.custom.html",
        "formatted_body": format!("<pre><code>{}</code></pre>",
            text::html_escape(&text::clean(&m.body, 16 * 1024))),
    });
    Ok(Request::json("PUT", url, &body).header("Authorization", format!("Bearer {access}")))
}

/// Reads the answer: 200 with the `event_id`.
pub fn outcome(r: &Response) -> Result<Delivered, Failure> {
    let json = r.json();
    if (200..300).contains(&r.status) {
        let id = json
            .as_ref()
            .and_then(|j| j.get("event_id"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        return Ok(Delivered { receipt: id });
    }
    let get = |k: &str| {
        json.as_ref()
            .and_then(|j| j.get(k))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned()
    };
    let (code, error) = (get("errcode"), get("error"));
    let mut f = status_failure(r.status, &format!("{code} {error}"));
    if code == "M_LIMIT_EXCEEDED" {
        f.retryable = true;
    }
    Err(f)
}
