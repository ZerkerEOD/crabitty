//! The phone's relay requests for push (mobile spec 8.2, 18.5; Phase 6
//! spec 10.3; the relay client's `WIRE.md`): the unsigned
//! `GET /v1/push/providers` and `GET /v1/push/vapid`, and the device-role
//! signed `POST /v1/push`, `DELETE /v1/push/{id}` and `GET /v1/inbox`,
//! with `<Brand>-Public-Key` and, when held, `<Brand>-Grant`. The
//! device's relay grant comes from the grant service of the configured
//! relay (Phase 6 spec 9.3, 10.1).
//!
//! The requests are built here from the relay client's public pieces
//! (its signed-header builder, sequencer and answer parsers) because its
//! `register_push` does not know the `webpush` provider yet (an additive
//! change to the relay client crate the integration owner may make; the
//! bytes are the same).

use std::path::PathBuf;
use std::sync::Arc;

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_grant::{Grant, GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use hermitty_relay_client::answers::{self, ErrorCode, InboxPage, MAX_ANSWER, json_shape_ok};
use hermitty_relay_client::encoding::{b64_decode, b64_encode, hex_encode};
use hermitty_relay_client::hosted::check_grant;
use hermitty_relay_client::{
    Exchange, HttpRequest, HttpResponse, RelayError, RelayUrl, Role, grant_header_name,
    public_key_header_name, signed_headers_with,
};
use serde::{Deserialize, Serialize};

use super::Registration;
use crate::api::ctx::Ctx;
use crate::api::{MobilePlatform, PushProvider};

/// The key-store service of grants (`<APP_ID>.grants`, 6.2).
fn grant_service() -> String {
    format!("{}.grants", hermitty_brand::APP_ID)
}

/// The key-store service of service credentials (`<APP_ID>.services`, 6.2).
fn credential_service() -> String {
    format!("{}.services", hermitty_brand::APP_ID)
}

/// Grants are renewed when less than this remains (Phase 6 spec 9.6).
const GRANT_MARGIN_S: u64 = 3600;

fn check(r: &HttpResponse, want: u16) -> Result<(), RelayError> {
    match r.status {
        s if s == want => Ok(()),
        s @ 400..=599 => Err(RelayError::Relay {
            status: s,
            code: answers::error_code(&r.body),
        }),
        300..=399 => Err(RelayError::Malformed("redirect refused".into())),
        _ => Err(RelayError::Malformed("unexpected status".into())),
    }
}

/// A device-role signed request with the device headers.
fn signed(
    ctx: &Arc<Ctx>,
    ex: &dyn Exchange,
    relay: &RelayUrl,
    method: &str,
    target: &str,
    body: Vec<u8>,
    grant: Option<&str>,
) -> Result<HttpResponse, RelayError> {
    let key = ctx
        .signer
        .signer()
        .map_err(|_| RelayError::Invalid("device key (the keystore failed)"))?;
    let seqs = ctx.push.sequencer(ctx);
    let ticket = seqs.begin(key.key_id(), Role::Device, relay.origin())?;
    let mut headers = signed_headers_with(
        &*key,
        method,
        target,
        &body,
        ticket.seq(),
        ctx.clock.now_ms(),
    )?;
    headers.push((public_key_header_name(), b64_encode(&key.public().sec1())));
    if let Some(g) = grant {
        check_grant(g)?;
        headers.push((grant_header_name(), g.to_owned()));
    }
    if !body.is_empty() {
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    let answer = ex.exchange(HttpRequest {
        method: method.into(),
        url: relay.url(target),
        headers,
        body,
    });
    drop(ticket);
    answer.map_err(RelayError::Exchange)
}

fn get(ex: &dyn Exchange, relay: &RelayUrl, target: &str) -> Result<HttpResponse, RelayError> {
    ex.exchange(HttpRequest {
        method: "GET".into(),
        url: relay.url(target),
        headers: Vec::new(),
        body: Vec::new(),
    })
    .map_err(RelayError::Exchange)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvidersJson {
    providers: Vec<String>,
}

/// `GET /v1/push/providers` (18.5): the relay's enabled providers;
/// `None` when the relay predates the route (`404`: it may still accept
/// the registration).
pub fn providers(ex: &dyn Exchange, relay: &RelayUrl) -> Result<Option<Vec<String>>, RelayError> {
    let a = get(ex, relay, "/v1/push/providers")?;
    if a.status == 404 {
        return Ok(None);
    }
    check(&a, 200)?;
    if a.body.len() > MAX_ANSWER || !json_shape_ok(&a.body, 2) {
        return Err(RelayError::Malformed("providers answer".into()));
    }
    let j: ProvidersJson = serde_json::from_slice(&a.body)
        .map_err(|_| RelayError::Malformed("providers answer".into()))?;
    if j.providers.len() > 16 || j.providers.iter().any(|p| p.len() > 32) {
        return Err(RelayError::Malformed("providers answer".into()));
    }
    Ok(Some(j.providers))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VapidJson {
    key: String,
}

/// `GET /v1/push/vapid` (18.5): the relay's VAPID public key (base64url
/// of 65 bytes), checked; `None` when the relay has none.
pub fn vapid(ex: &dyn Exchange, relay: &RelayUrl) -> Result<Option<String>, RelayError> {
    let a = get(ex, relay, "/v1/push/vapid")?;
    if a.status == 404 {
        return Ok(None);
    }
    check(&a, 200)?;
    if a.body.len() > MAX_ANSWER || !json_shape_ok(&a.body, 1) {
        return Err(RelayError::Malformed("VAPID answer".into()));
    }
    let j: VapidJson = serde_json::from_slice(&a.body)
        .map_err(|_| RelayError::Malformed("VAPID answer".into()))?;
    match b64_decode(&j.key) {
        Some(k) if k.len() == 65 && k[0] == 4 => Ok(Some(j.key)),
        _ => Err(RelayError::Malformed("VAPID answer".into())),
    }
}

#[derive(Serialize)]
struct RegisterBody<'a> {
    provider: &'a str,
    token: &'a str,
}

/// `POST /v1/push` (Phase 6 spec 10.3): the `push_id` of the `201`.
pub fn register(
    ctx: &Arc<Ctx>,
    ex: &dyn Exchange,
    relay: &RelayUrl,
    reg: &Registration,
    grant: Option<&str>,
) -> Result<[u8; 16], RelayError> {
    let body = serde_json::to_vec(&RegisterBody {
        provider: reg.provider.wire(),
        token: &reg.token,
    })
    .map_err(|_| RelayError::Invalid("push registration body"))?;
    let a = signed(ctx, ex, relay, "POST", "/v1/push", body, grant)?;
    check(&a, 201)?;
    answers::parse_push_registration(&a.body)
}

/// `DELETE /v1/push/{id}`: `204`, or `404` (already gone) counts as done.
pub fn delete(
    ctx: &Arc<Ctx>,
    ex: &dyn Exchange,
    relay: &RelayUrl,
    push_id: &[u8; 16],
    grant: Option<&str>,
) -> Result<(), RelayError> {
    let target = format!("/v1/push/{}", hex_encode(push_id));
    let a = signed(ctx, ex, relay, "DELETE", &target, Vec::new(), grant)?;
    match check(&a, 204) {
        Err(e) if e.code() == Some(ErrorCode::NotFound) => Ok(()),
        other => other,
    }
}

/// One inbox page after `after` without waiting (Phase 5 spec 15.3).
pub fn inbox(
    ctx: &Arc<Ctx>,
    ex: &dyn Exchange,
    relay: &RelayUrl,
    after: u64,
) -> Result<InboxPage, RelayError> {
    let target = format!("/v1/inbox?after={after}&wait=0");
    let a = signed(ctx, ex, relay, "GET", &target, Vec::new(), None)?;
    check(&a, 200)?;
    answers::parse_inbox(&a.body, after)
}

/// The relay the user configured (5.8), as an origin; `None` when unset.
/// Read from the hosts module's settings (their redacted URL carries no
/// credential; only its origin is used here).
fn configured_relay(ctx: &Arc<Ctx>) -> Option<String> {
    let s = crate::hosts::settings(ctx);
    let raw = s.relay_url_redacted?;
    ServiceUrl::parse(&raw, Service::Relay)
        .ok()
        .map(|u| u.origin())
}

fn subject(ctx: &Arc<Ctx>) -> Option<Subject> {
    let key = ctx.signer.signer().ok()?;
    let install = PathBuf::from(&ctx.config.state_dir)
        .join("device")
        .join("install-id");
    let install_id = hermitty_grant::install_id(&install).ok()?;
    let mut name = String::new();
    for c in ctx.config.device_name.chars().filter(|c| !c.is_control()) {
        if name.len() + c.len_utf8() > 64 {
            break;
        }
        name.push(c);
    }
    Some(Subject {
        key: key.public(),
        class: SubjectClass::Device,
        platform: match ctx.config.platform {
            MobilePlatform::Android => hermitty_grant::Platform::Android,
            MobilePlatform::Ios => hermitty_grant::Platform::Ios,
        },
        install_id,
        name: (!name.is_empty()).then_some(name),
    })
}

/// The device subject's relay grant for `relay` (8.2 step 3): only when
/// `relay` is the configured relay and its credential is stored. A held
/// grant with an hour left is used as it is; otherwise one is requested
/// from the grant service and kept in the key store.
pub fn device_grant(ctx: &Arc<Ctx>, relay: &RelayUrl) -> Option<Zeroizing<String>> {
    let configured = configured_relay(ctx)?;
    if configured != relay.origin() {
        return None;
    }
    let key = ctx.signer.signer().ok()?;
    let me = key.key_id();
    let name = format!("relay-{}", me.hex());
    let now_s = ctx.clock.now_ms() / 1000;
    if let Ok(Some(v)) = ctx.keys.get(&grant_service(), &name) {
        let v = Zeroizing::new(v);
        if let Some(g) = std::str::from_utf8(&v)
            .ok()
            .and_then(|s| Grant::parse(s).ok())
            && g.svc == Service::Relay
            && g.sub == me
            && g.exp_s > now_s + GRANT_MARGIN_S
        {
            return Some(Zeroizing::new(g.raw().to_owned()));
        }
    }
    let cred = Zeroizing::new(ctx.keys.get(&credential_service(), "relay").ok()??);
    let cred = Zeroizing::new(std::str::from_utf8(&cred).ok()?.to_owned());
    let settings = crate::hosts::settings(ctx);
    let url = ServiceUrl::parse(settings.relay_url_redacted.as_deref()?, Service::Relay)
        .ok()?
        .with_credential(Some(&cred))?;
    let origin = RelayUrl::parse(&url.origin()).ok()?;
    let ex = super::link::backend(ctx).exchange(ctx, &origin);
    let sub = subject(ctx)?;
    let outcomes = hermitty_grant::request_grants(&*ex, &url, std::slice::from_ref(&sub)).ok()?;
    match outcomes.into_iter().next()? {
        GrantOutcome::Granted(g) if g.svc == Service::Relay && g.sub == me => {
            let _ = ctx.keys.put(&grant_service(), &name, g.raw().as_bytes());
            Some(Zeroizing::new(g.raw().to_owned()))
        }
        _ => None,
    }
}

/// The failure code of a relay error (texts: `super::failure_text`).
#[must_use]
pub fn failure_code(e: &RelayError) -> &'static str {
    match e {
        RelayError::Exchange(_) => super::FAIL_RELAY_UNREACHABLE,
        RelayError::Relay {
            code: ErrorCode::BadRequest,
            ..
        } => super::FAIL_BAD_TOKEN,
        RelayError::Relay {
            code: ErrorCode::Limited,
            ..
        }
        | RelayError::Busy => super::FAIL_RELAY_BUSY,
        RelayError::Relay {
            code: ErrorCode::Stale,
            ..
        } => super::FAIL_CLOCK,
        _ => super::FAIL_RELAY_REFUSED,
    }
}

impl PushProvider {
    /// The relay's spelling.
    #[must_use]
    pub(crate) fn wire(&self) -> &'static str {
        match self {
            Self::Apns => "apns",
            Self::Fcm => "fcm",
            Self::WebPush => "webpush",
            Self::UnifiedPush => "unifiedpush",
            Self::Fake => "fake",
        }
    }
}
