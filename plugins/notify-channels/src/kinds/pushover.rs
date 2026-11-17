//! `pushover`: a message through the Pushover Message API.
//!
//! Follows "Pushover Message API", <https://pushover.net/api>: a `POST` to
//! `https://api.pushover.net/1/messages.json` with form parameters `token`
//! (the application's API token), `user` (the user or group key),
//! `message` (at most 1024 characters), `title` (at most 250) and
//! `priority` (-2 to 2; 2, emergency, needs `retry` and `expire`, so it is
//! not offered). Without `html=1` the message is plain text. The answer is
//! JSON: `{"status":1,"request":"<id>"}`, or a 4xx with `"status":0` and
//! an `errors` list; 5xx and network errors are to be retried, 4xx not.
//! Written from memory of that page without network access
//! (2026-11-17): Unverified until checked against it.
//!
//! Options: `user` (required, the user or group key: 30 letters and
//! digits), `priority` (-2 to 1), `device` (optional device name).
//! Secret: the application's API token (required).

use super::{Delivered, Failure, Message, need_secret, status_failure, token};
use crate::http::{Request, Response, Secret};
use crate::options::Options;
use crate::text;

/// The API's message endpoint.
pub const ENDPOINT: &str = "https://api.pushover.net/1/messages.json";

/// A channel's checked options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The user or group key.
    pub user: String,
    /// -2 to 1.
    pub priority: Option<i64>,
    /// One device of the user, or all.
    pub device: Option<String>,
}

fn key_ok(s: &str) -> bool {
    s.len() == 30 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl Config {
    /// Checks the options.
    pub fn from_options(o: &Options) -> Result<Self, String> {
        o.only(&["user", "priority", "device"])?;
        let user = o.required_str("user")?;
        if !key_ok(user) {
            return Err("option \"user\": the user or group key has 30 letters and digits".into());
        }
        let device = match o.str("device")? {
            Some(d) if !d.is_empty() => {
                if d.len() > 25
                    || !d
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    return Err(
                        "option \"device\": letters, digits, _ and - only, at most 25".into(),
                    );
                }
                Some(d.to_owned())
            }
            _ => None,
        };
        Ok(Self {
            user: user.to_owned(),
            priority: o.int("priority", -2, 1)?,
            device,
        })
    }
}

/// The request (form-encoded `POST`).
pub fn request(c: &Config, m: &Message, secret: Option<&Secret>) -> Result<Request, Failure> {
    let app = token(need_secret(secret, "application API token")?, "API token")?;
    let title = text::plain(&m.title, 250);
    let message = text::plain(&m.body, 1024);
    let priority = c.priority.map(|p| p.to_string());
    let mut pairs = vec![
        ("token", app),
        ("user", c.user.as_str()),
        ("title", title.as_str()),
        ("message", message.as_str()),
    ];
    if let Some(p) = &priority {
        pairs.push(("priority", p.as_str()));
    }
    if let Some(d) = &c.device {
        pairs.push(("device", d.as_str()));
    }
    Ok(Request {
        method: "POST",
        url: ENDPOINT.into(),
        headers: vec![(
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        )],
        body: text::form_urlencode(&pairs).into_bytes(),
    })
}

/// Reads the answer: `status` 1 with the `request` id.
pub fn outcome(r: &Response) -> Result<Delivered, Failure> {
    let json = r.json();
    let status = json
        .as_ref()
        .and_then(|j| j.get("status"))
        .and_then(serde_json::Value::as_i64);
    if (200..300).contains(&r.status) && status == Some(1) {
        let id = json
            .as_ref()
            .and_then(|j| j.get("request"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        return Ok(Delivered { receipt: id });
    }
    let reason = json
        .as_ref()
        .and_then(|j| j.get("errors"))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    if (200..300).contains(&r.status) {
        return Err(Failure::fatal(format!(
            "answered {} without success: {}",
            r.status,
            text::reason(&reason)
        )));
    }
    Err(status_failure(r.status, &reason))
}
