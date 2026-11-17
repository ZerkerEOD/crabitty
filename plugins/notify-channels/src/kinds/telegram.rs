//! `telegram`: a message from a Telegram bot.
//!
//! Follows the Telegram Bot API, <https://core.telegram.org/bots/api>:
//! - "Making requests": `https://api.telegram.org/bot<token>/METHOD_NAME`,
//!   JSON bodies accepted; every answer is an object with `ok`, and on
//!   failure `error_code`, `description` and optionally
//!   `parameters.retry_after` (flood control, 429).
//! - "sendMessage": `chat_id` (an integer or `@channelusername`), `text`
//!   (1 to 4096 characters after entity parsing), `parse_mode`,
//!   `link_preview_options` (`is_disabled`); the result is the sent
//!   Message with its `message_id`.
//! - "HTML style": `<pre>` for preformatted text, and `<`, `>`, `&` (and
//!   `"`) given as entities; inside `<pre>` nothing is parsed as a link.
//!
//! Written from memory of that page without network access (2026-11-17):
//! Unverified until checked against it.
//!
//! The token sits in the URL's path, so no error message ever contains
//! the URL ([`crate::kinds::deliver`] also scrubs the secret).
//!
//! Options: `chat_id` (required). Secret: the bot token (required,
//! `<digits>:<letters, digits, _ and ->`).

use super::{Delivered, Failure, Message, need_secret, status_failure};
use crate::http::{Request, Response, Secret};
use crate::options::Options;
use crate::text;

/// The Bot API's origin.
pub const API: &str = "https://api.telegram.org";

/// The `chat_id` as sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatId {
    /// A numeric chat id (negative for groups and channels).
    Id(i64),
    /// `@channelusername`.
    Name(String),
}

/// A channel's checked options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The chat.
    pub chat: ChatId,
}

impl Config {
    /// Checks the options.
    pub fn from_options(o: &Options) -> Result<Self, String> {
        o.only(&["chat_id"])?;
        let bad = || "option \"chat_id\": a chat id (integer) or @channelusername".to_string();
        let chat = match o.get("chat_id") {
            Some(serde_json::Value::Number(n)) => ChatId::Id(n.as_i64().ok_or_else(bad)?),
            Some(serde_json::Value::String(s)) => {
                if let Ok(n) = s.parse::<i64>() {
                    ChatId::Id(n)
                } else if let Some(name) = s.strip_prefix('@')
                    && (5..=32).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    ChatId::Name(s.clone())
                } else {
                    return Err(bad());
                }
            }
            _ => return Err(bad()),
        };
        Ok(Self { chat })
    }
}

/// Checks a bot token (`123456:ABC-DEF...`).
pub fn bot_token(secret: &Secret) -> Result<&str, Failure> {
    let t = secret.expose();
    let ok = t.split_once(':').is_some_and(|(id, key)| {
        (1..=20).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_digit())
            && (20..=100).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    if ok {
        Ok(t)
    } else {
        Err(Failure::fatal(
            "the channel's secret is not a Telegram bot token",
        ))
    }
}

/// The request (`POST /bot<token>/sendMessage`).
pub fn request(c: &Config, m: &Message, secret: Option<&Secret>) -> Result<Request, Failure> {
    let tok = bot_token(need_secret(secret, "bot token")?)?;
    let chat = match &c.chat {
        ChatId::Id(n) => serde_json::Value::from(*n),
        ChatId::Name(s) => serde_json::Value::from(s.as_str()),
    };
    let body = serde_json::json!({
        "chat_id": chat,
        // 4096 characters after parsing; the escaped text inside <pre> is
        // what counts, so the cut is made before escaping, with room left.
        "text": text::html_pre(&m.body, 3500),
        "parse_mode": "HTML",
        "link_preview_options": { "is_disabled": true },
    });
    Ok(Request::json(
        "POST",
        format!("{API}/bot{tok}/sendMessage"),
        &body,
    ))
}

/// Reads the answer: `ok` true with `result.message_id`.
pub fn outcome(r: &Response) -> Result<Delivered, Failure> {
    let json = r.json();
    let ok = json
        .as_ref()
        .and_then(|j| j.get("ok"))
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if (200..300).contains(&r.status) && ok {
        let id = json
            .as_ref()
            .and_then(|j| j.pointer("/result/message_id"))
            .and_then(serde_json::Value::as_i64)
            .map(|n| n.to_string());
        return Ok(Delivered { receipt: id });
    }
    let reason = json
        .as_ref()
        .and_then(|j| j.get("description"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if (200..300).contains(&r.status) {
        return Err(Failure::fatal(format!(
            "answered {} without ok: {}",
            r.status,
            text::reason(reason)
        )));
    }
    Err(status_failure(r.status, reason))
}
