//! `discord`: a message through a Discord channel webhook.
//!
//! Follows Discord's developer documentation "Webhook Resource", "Execute
//! Webhook", <https://discord.com/developers/docs/resources/webhook#execute-webhook>:
//! a `POST` of JSON to `https://discord.com/api/webhooks/{webhook.id}/{webhook.token}`
//! with `content` (at most 2000 characters), `allowed_mentions` (here
//! `{"parse": []}`: no `@everyone`, role or user mention is honoured) and
//! `flags` (here `SUPPRESS_EMBEDS`, 1 << 2: no link previews, "Message
//! Resource", "Message Flags"). With the query `wait=true` the answer is
//! the created message with its `id`. Rate limits ("Topics", "Rate
//! Limits") answer 429. Written from memory of those pages without network
//! access (2026-11-17): Unverified until checked against them.
//!
//! The text goes into a fenced code block, where Discord renders no
//! Markdown, mention or link ([`text::discord_code_block`]).
//!
//! Options: none. Secret: the webhook URL (required; it holds the
//! webhook's token).

use super::{Delivered, Failure, Message, need_secret, status_failure};
use crate::http::{Request, Response, Secret};
use crate::options::{Options, Url};
use crate::text;

/// Hosts Discord serves webhooks on.
const HOSTS: &[&str] = &[
    "discord.com",
    "discordapp.com",
    "canary.discord.com",
    "ptb.discord.com",
];

/// A channel's checked options (none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config;

impl Config {
    /// Checks the options.
    pub fn from_options(o: &Options) -> Result<Self, String> {
        o.only(&[])?;
        Ok(Self)
    }
}

/// Checks a webhook URL: `https://discord.com/api[/v<N>]/webhooks/<id>/<token>`.
/// Errors never repeat the URL.
pub fn webhook_url(s: &str) -> Result<Url, Failure> {
    let bad = || Failure::fatal("the channel's secret is not a Discord webhook URL");
    let u = Url::parse(s).map_err(|_| bad())?;
    if u.scheme != "https" || u.port != 443 || !HOSTS.contains(&u.host.as_str()) {
        return Err(bad());
    }
    let parts: Vec<&str> = u.path.split('/').collect();
    let rest = match parts.as_slice() {
        ["", "api", "webhooks", rest @ ..] => rest,
        ["", "api", v, "webhooks", rest @ ..]
            if v.len() > 1 && v.starts_with('v') && v[1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            rest
        }
        _ => return Err(bad()),
    };
    match rest {
        [id, tok]
            if !id.is_empty()
                && id.len() <= 20
                && id.bytes().all(|b| b.is_ascii_digit())
                && !tok.is_empty()
                && tok.len() <= 128
                && tok
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
        {
            Ok(u)
        }
        _ => Err(bad()),
    }
}

/// The request (`POST <webhook>?wait=true`).
pub fn request(_c: &Config, m: &Message, secret: Option<&Secret>) -> Result<Request, Failure> {
    let u = webhook_url(need_secret(secret, "webhook URL")?.expose())?;
    let body = serde_json::json!({
        "content": text::discord_code_block(&m.body, 2000),
        "allowed_mentions": { "parse": [] },
        "flags": 4,
    });
    Ok(Request::json(
        "POST",
        format!("{}{}?wait=true", u.origin(), u.path),
        &body,
    ))
}

/// Reads the answer: 200 with the message (`id`), or 204 without.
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
    let reason = json
        .as_ref()
        .and_then(|j| j.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Err(status_failure(r.status, reason))
}
