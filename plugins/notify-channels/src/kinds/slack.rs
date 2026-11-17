//! `slack`: a message through a Slack incoming webhook.
//!
//! Follows Slack's "Sending messages using incoming webhooks",
//! <https://api.slack.com/messaging/webhooks>: a `POST` of JSON with a
//! `text` field to the webhook URL
//! (`https://hooks.slack.com/services/T.../B.../...`); success is HTTP 200
//! with the body `ok`, failures are 4xx with a short code as the body
//! (`invalid_payload`, `no_service`, `channel_not_found`,
//! `action_prohibited`, ...). Escaping follows "Formatting text for app
//! surfaces", "Escaping text",
//! <https://api.slack.com/reference/surfaces/formatting#escaping>: `&`,
//! `<` and `>` become `&amp;`, `&lt;` and `&gt;` (so no `<!channel>`
//! mention or `<url|label>` link can be formed), and the text sits in a
//! preformatted block; `unfurl_links` and `unfurl_media` are false.
//! Written from memory of those pages without network access
//! (2026-11-17): Unverified until checked against them.
//!
//! Options: none. Secret: the webhook URL (required; it is the
//! credential).

use super::{Delivered, Failure, Message, need_secret, status_failure};
use crate::http::{Request, Response, Secret};
use crate::options::{Options, Url};
use crate::text;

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

/// Checks a webhook URL: `https://hooks.slack.com/services/...`. Errors
/// never repeat the URL.
pub fn webhook_url(s: &str) -> Result<Url, Failure> {
    let bad = || Failure::fatal("the channel's secret is not a Slack incoming webhook URL");
    let u = Url::parse(s).map_err(|_| bad())?;
    let ok = u.scheme == "https"
        && u.port == 443
        && u.host == "hooks.slack.com"
        && u.path.strip_prefix("/services/").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'/' || b == b'_' || b == b'-')
        });
    if ok { Ok(u) } else { Err(bad()) }
}

/// The request (`POST <webhook>`).
pub fn request(_c: &Config, m: &Message, secret: Option<&Secret>) -> Result<Request, Failure> {
    let u = webhook_url(need_secret(secret, "webhook URL")?.expose())?;
    let body = serde_json::json!({
        "text": text::slack_code_block(&m.body, 3000),
        "unfurl_links": false,
        "unfurl_media": false,
    });
    Ok(Request::json(
        "POST",
        format!("{}{}", u.origin(), u.path),
        &body,
    ))
}

/// Reads the answer: 200 `ok`.
pub fn outcome(r: &Response) -> Result<Delivered, Failure> {
    let body = String::from_utf8_lossy(&r.body);
    if (200..300).contains(&r.status) {
        return Ok(Delivered { receipt: None });
    }
    Err(status_failure(r.status, &body))
}
