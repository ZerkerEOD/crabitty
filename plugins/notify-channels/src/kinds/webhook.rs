//! `webhook`: the event envelope POSTed to any URL, signed.
//!
//! Our own format (remote-sessions spec 14.2; `WEBHOOK.md` beside this
//! crate's manifest is the receiver's description): the body is the spec
//! 12.1 envelope exactly as the core produced it (`Content-Type:
//! application/json`), with `X-<Brand>-Timestamp` and
//! `X-<Brand>-Signature: sha256=<hex HMAC-SHA256(secret, timestamp "."
//! body)>` ([`crate::sign`]). Any 2xx is delivered; the event's `id` in
//! the body lets a receiver drop a repeated delivery.
//!
//! Options: `url` (required). Secret: the signing key (required, at least
//! 16 bytes).

use super::{Delivered, Failure, need_secret, status_failure};
use crate::http::{Request, Response, Secret};
use crate::options::{Options, Url};
use crate::sign;

/// Shortest signing key.
pub const MIN_KEY: usize = 16;

/// A channel's checked options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Where to send.
    pub url: Url,
    /// The URL exactly as configured (with its query).
    pub raw: String,
}

impl Config {
    /// Checks the options.
    pub fn from_options(o: &Options) -> Result<Self, String> {
        o.only(&["url"])?;
        let raw = o.required_str("url")?;
        let url = Url::parse(raw).map_err(|e| format!("option \"url\": {e}"))?;
        Ok(Self {
            raw: format!("{}{}", url.origin(), url.path),
            url,
        })
    }
}

/// The request: the envelope, signed at `now_s`.
pub fn request(
    c: &Config,
    envelope_json: &str,
    secret: Option<&Secret>,
    now_s: u64,
) -> Result<Request, Failure> {
    let key = need_secret(secret, "signing key")?.expose();
    if key.len() < MIN_KEY {
        return Err(Failure::fatal(format!(
            "the channel's signing key is shorter than {MIN_KEY} bytes"
        )));
    }
    let body = envelope_json.as_bytes().to_vec();
    let signature = sign::signature(key.as_bytes(), now_s, &body);
    Ok(Request {
        method: "POST",
        url: c.raw.clone(),
        headers: vec![
            ("Content-Type".into(), "application/json".into()),
            (sign::timestamp_header(), now_s.to_string()),
            (sign::signature_header(), signature),
        ],
        body,
    })
}

/// Reads the answer: any 2xx.
pub fn outcome(r: &Response) -> Result<Delivered, Failure> {
    if (200..300).contains(&r.status) {
        return Ok(Delivered { receipt: None });
    }
    Err(status_failure(r.status, ""))
}
