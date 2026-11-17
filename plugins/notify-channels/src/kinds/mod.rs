//! The channel kinds and the two calls of `notify-channel`.
//!
//! Each kind module has the same shape: `Config::from_options` (what
//! `validate` checks), `request` (the one function that knows the
//! service's request shape, citing the public document it follows) and
//! `outcome` (reads the service's answer). [`deliver`] runs them through
//! a [`Fetch`].
//!
//! Status codes: 2xx is delivered (each kind may look closer); 408, 425,
//! 429 and 5xx are retried; other answers are not. Network errors are
//! retried; a refusal by the host's broker (`denied`, `invalid`) is not.

pub mod discord;
pub mod gotify;
pub mod matrix;
pub mod ntfy;
pub mod pushover;
pub mod slack;
pub mod telegram;
pub mod webhook;

use crate::http::{Fetch, Request, Response, Secret};
use crate::options::{Options, Url};
use crate::text;

/// The kinds this plugin provides (the manifest's `[[channel_kind]]` ids).
pub const KINDS: &[&str] = &[
    "ntfy", "gotify", "pushover", "matrix", "discord", "slack", "telegram", "webhook",
];

/// One delivery (the WIT `notify-channel.delivery`, as plain values).
#[derive(Clone, PartialEq, Eq)]
pub struct Delivery {
    /// The event's id (ULID): the same on every retry.
    pub event_id: String,
    /// The configured channel's name.
    pub channel: String,
    /// Its kind.
    pub kind: String,
    /// `[notify.channel.options]` as JSON.
    pub options_json: String,
    /// The channel's secret, resolved by the core for this call only.
    pub secret: Option<Secret>,
    /// The rendered text (untrusted parts inside).
    pub text: String,
    /// The spec 12.1 envelope.
    pub envelope_json: String,
    /// 1 for the first attempt.
    pub attempt: u32,
}

impl std::fmt::Debug for Delivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delivery")
            .field("event_id", &self.event_id)
            .field("channel", &self.channel)
            .field("kind", &self.kind)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// A delivery the service accepted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Delivered {
    /// The service's id for the message (at most 256 bytes), if any.
    pub receipt: Option<String>,
}

/// A delivery that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The core retries with backoff when true.
    pub retryable: bool,
    /// For the event log (at most 1 KiB; never the secret).
    pub message: String,
}

impl Failure {
    /// A failure worth retrying.
    pub fn retry(message: impl Into<String>) -> Self {
        Self {
            retryable: true,
            message: message.into(),
        }
    }
    /// A failure retrying cannot fix.
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            retryable: false,
            message: message.into(),
        }
    }
}

/// What a kind sends: a title (one line) and the body (the rendered text),
/// both still unescaped; each kind escapes for its own format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The first line of the text.
    pub title: String,
    /// The whole text.
    pub body: String,
}

impl Message {
    /// From a delivery's rendered text.
    pub fn from_text(text: &str) -> Self {
        Self {
            title: text::title_of(text, 250),
            body: text::clean(text, 16 * 1024),
        }
    }
}

enum Config {
    Ntfy(ntfy::Config),
    Gotify(gotify::Config),
    Pushover(pushover::Config),
    Matrix(matrix::Config),
    Discord(discord::Config),
    Slack(slack::Config),
    Telegram(telegram::Config),
    Webhook(webhook::Config),
}

fn config(kind: &str, options_json: &str) -> Result<Config, String> {
    let o = Options::parse(options_json)?;
    Ok(match kind {
        "ntfy" => Config::Ntfy(ntfy::Config::from_options(&o)?),
        "gotify" => Config::Gotify(gotify::Config::from_options(&o)?),
        "pushover" => Config::Pushover(pushover::Config::from_options(&o)?),
        "matrix" => Config::Matrix(matrix::Config::from_options(&o)?),
        "discord" => Config::Discord(discord::Config::from_options(&o)?),
        "slack" => Config::Slack(slack::Config::from_options(&o)?),
        "telegram" => Config::Telegram(telegram::Config::from_options(&o)?),
        "webhook" => Config::Webhook(webhook::Config::from_options(&o)?),
        other => {
            return Err(format!(
                "this plugin provides no channel kind {:?}",
                text::one_line(other, 40)
            ));
        }
    })
}

/// `notify-channel.validate`: checks a channel's options.
pub fn validate(kind: &str, options_json: &str) -> Result<(), String> {
    config(kind, options_json).map(drop)
}

/// The host a channel's options send to, for the channel's
/// `allow_private` exception (spec 14.1): the server of `ntfy`, `gotify`
/// and `matrix`, the URL of `webhook`. `None` for the kinds whose
/// endpoint is a fixed public service or lives in the secret (Slack and
/// Discord webhook URLs), and for options that do not validate. The
/// daemon applies the same rule (`options.server`, `options.homeserver`,
/// `options.url`); see the CHAN report for its side.
pub fn endpoint_host(kind: &str, options_json: &str) -> Option<String> {
    match config(kind, options_json).ok()? {
        Config::Ntfy(c) => Some(c.server.host),
        Config::Gotify(c) => Some(c.server.host),
        Config::Matrix(c) => Some(c.homeserver.host),
        Config::Webhook(c) => Some(c.url.host),
        _ => None,
    }
}

/// `notify-channel.deliver`: builds the kind's request, sends it through
/// `fetch` and reads the answer. `now_s` is the wall clock in Unix seconds
/// (the webhook's timestamp). Every message returned has the secret
/// scrubbed from it.
pub fn deliver(d: &Delivery, now_s: u64, fetch: &mut dyn Fetch) -> Result<Delivered, Failure> {
    let r = deliver_inner(d, now_s, fetch);
    let scrub = |s: String| match &d.secret {
        Some(sec) if !sec.expose().is_empty() => s.replace(sec.expose(), "<redacted>"),
        _ => s,
    };
    match r {
        Ok(Delivered { receipt }) => Ok(Delivered {
            receipt: receipt
                .map(scrub)
                .map(|r| clip_bytes(&text::one_line(&r, 256), 256))
                .filter(|r| !r.is_empty()),
        }),
        Err(f) => Err(Failure {
            retryable: f.retryable,
            message: clip_bytes(&scrub(f.message), 1024),
        }),
    }
}

/// A kind's answer reader.
type Reader = fn(&Response) -> Result<Delivered, Failure>;

fn deliver_inner(d: &Delivery, now_s: u64, fetch: &mut dyn Fetch) -> Result<Delivered, Failure> {
    let cfg = config(&d.kind, &d.options_json).map_err(Failure::fatal)?;
    let msg = Message::from_text(&d.text);
    let secret = d.secret.as_ref().filter(|s| !s.expose().is_empty());
    let (name, req, read): (&str, Request, Reader) = match &cfg {
            Config::Ntfy(c) => ("ntfy", ntfy::request(c, &msg, secret)?, ntfy::outcome),
            Config::Gotify(c) => ("Gotify", gotify::request(c, &msg, secret)?, gotify::outcome),
            Config::Pushover(c) => (
                "Pushover",
                pushover::request(c, &msg, secret)?,
                pushover::outcome,
            ),
            Config::Matrix(c) => (
                "Matrix",
                matrix::request(c, &msg, secret, &d.event_id, &d.channel)?,
                matrix::outcome,
            ),
            Config::Discord(c) => (
                "Discord",
                discord::request(c, &msg, secret)?,
                discord::outcome,
            ),
            Config::Slack(c) => ("Slack", slack::request(c, &msg, secret)?, slack::outcome),
            Config::Telegram(c) => (
                "Telegram",
                telegram::request(c, &msg, secret)?,
                telegram::outcome,
            ),
            Config::Webhook(c) => (
                "the webhook",
                webhook::request(c, &d.envelope_json, secret, now_s)?,
                webhook::outcome,
            ),
        };
    let resp = fetch.fetch(&req).map_err(|e| Failure {
        retryable: e.retryable,
        message: format!("sending to {name} failed: {}", text::reason(&e.message)),
    })?;
    read(&resp).map_err(|f| Failure {
        retryable: f.retryable,
        message: format!("{name}: {}", f.message),
    })
}

/// The retry rule for a status code outside 2xx.
pub fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429) || status >= 500
}

/// A failure for a non-2xx answer, with the service's short reason.
pub fn status_failure(status: u16, reason: &str) -> Failure {
    let reason = text::reason(reason);
    let message = if reason.is_empty() {
        format!("answered {status}")
    } else {
        format!("answered {status}: {reason}")
    };
    Failure {
        retryable: retryable_status(status),
        message,
    }
}

/// A required secret, or the error that says it is missing.
pub fn need_secret<'a>(secret: Option<&'a Secret>, what: &str) -> Result<&'a Secret, Failure> {
    secret.ok_or_else(|| {
        Failure::fatal(format!(
            "the channel needs a secret ({what}): notify secret set"
        ))
    })
}

/// A secret used as a token in a header or a URL: 1 to 4096 visible
/// ASCII characters, so it can never break a header line or a path.
pub fn token<'a>(secret: &'a Secret, what: &str) -> Result<&'a str, Failure> {
    let t = secret.expose();
    if t.is_empty() || t.len() > 4096 || !t.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(Failure::fatal(format!(
            "the channel's secret is not a valid {what}"
        )));
    }
    Ok(t)
}

/// A `server`-like option: an `http(s)` URL.
pub fn url_option(o: &Options, key: &str, default: Option<&str>) -> Result<Url, String> {
    let v = match (o.str(key)?, default) {
        (Some(v), _) if !v.is_empty() => v,
        (_, Some(d)) => d,
        _ => return Err(format!("option {key:?} is required")),
    };
    Url::parse(v).map_err(|e| format!("option {key:?}: {e}"))
}

fn clip_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FetchError;

    struct Echo(Result<Response, FetchError>);
    impl Fetch for Echo {
        fn fetch(&mut self, _: &Request) -> Result<Response, FetchError> {
            self.0.clone()
        }
    }

    fn delivery(kind: &str, options: &str, secret: &str) -> Delivery {
        Delivery {
            event_id: "01JD3K7Q8W2N5X0V6B9C4M1R7T".into(),
            channel: "c".into(),
            kind: kind.into(),
            options_json: options.into(),
            secret: Some(Secret::new(secret)),
            text: "title\nbody".into(),
            envelope_json: "{}".into(),
            attempt: 1,
        }
    }

    #[test]
    fn secrets_are_scrubbed_from_errors_and_receipts() {
        let tok = "123456789:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let d = delivery("telegram", r#"{"chat_id":"1"}"#, tok);
        let mut f = Echo(Err(FetchError {
            retryable: true,
            message: format!("could not reach https://api.telegram.org/bot{tok}/x"),
        }));
        let e = deliver(&d, 0, &mut f).unwrap_err();
        assert!(!e.message.contains(tok) && e.retryable, "{e:?}");
        let mut f = Echo(Ok(Response {
            status: 400,
            headers: vec![],
            body: format!(r#"{{"ok":false,"error_code":400,"description":"bad {tok}"}}"#)
                .into_bytes(),
        }));
        let e = deliver(&d, 0, &mut f).unwrap_err();
        assert!(!e.message.contains(tok) && !e.retryable, "{e:?}");
        assert!(!format!("{d:?}").contains(tok));
    }

    #[test]
    fn unknown_kinds_and_bad_options() {
        assert!(validate("desktop", "{}").is_err());
        assert!(validate("ntfy", "{}").is_err());
        assert!(validate("ntfy", r#"{"topic":"a","bogus":1}"#).is_err());
        assert!(validate("ntfy", r#"{"topic":"alerts"}"#).is_ok());
    }

    #[test]
    fn endpoint_hosts_for_allow_private() {
        assert_eq!(
            endpoint_host("ntfy", r#"{"topic":"a","server":"https://ntfy.lan:8080"}"#).as_deref(),
            Some("ntfy.lan")
        );
        assert_eq!(
            endpoint_host("ntfy", r#"{"topic":"a"}"#).as_deref(),
            Some("ntfy.sh")
        );
        assert_eq!(
            endpoint_host("webhook", r#"{"url":"https://10.0.0.5/hook"}"#).as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            endpoint_host("matrix", r#"{"homeserver":"https://m.lan","room":"!a:m.lan"}"#)
                .as_deref(),
            Some("m.lan")
        );
        assert_eq!(endpoint_host("slack", "{}"), None);
        assert_eq!(endpoint_host("ntfy", "{}"), None);
    }

    #[test]
    fn status_rules() {
        for s in [408, 425, 429, 500, 502, 503] {
            assert!(retryable_status(s));
        }
        for s in [400, 401, 403, 404, 410, 413] {
            assert!(!retryable_status(s));
        }
    }
}
