//! An in-process fake grant service for tests that need no Go (spec 9.7,
//! 23.3): an [`Exchange`] answering `POST /v1/grant`, `POST /v1/deny` and
//! `GET /v1/grant-key` the way the services' `internal/grant` handler does
//! (`WIRE.md`), with real Ed25519 grants from its own throw-away key.
//!
//! It plays the `none` authorizer until [`FakeGrantService::require_credential`]
//! names a credential (then the `static` one: a wrong or missing bearer is
//! `401 unauthorized`). It keeps only the SHA-256 of that credential and
//! logs requests without it, so a test can search the fake too. Limits it
//! puts into grants are whatever the test sets: tests use names such as
//! `example.limit` (the product has no limit values, 9.4).
//!
//! The service a grant names is the first path segment of the request URL
//! when that is `relay`, `sync` or `tunnel` (one origin fronting all three
//! with a path prefix, 26.2 item 1), else the fake's own
//! ([`FakeGrantService::with_service`], [`Service::Relay`] by default).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
use hermitty_crypto::{KeyId, PublicKey};
use hermitty_relay_client::answers::json_shape_ok;
use hermitty_relay_client::encoding::{b64_decode, b64_encode, hex_decode, hex_encode};
use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse};
use serde::Deserialize;

use crate::client::{
    DENY_PATH, GRANT_KEY_PATH, GRANT_PATH, MAX_BODY, MAX_DENY, MAX_SUBJECTS, code_ok, name_ok,
};
use crate::format::{self, Limits, MAX_LIFETIME_S, Payload};
use crate::{Grant, Service};

/// The claims of a grant (9.2), for tests that mint their own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claims {
    /// The service.
    pub svc: Service,
    /// The subject's key id.
    pub sub: KeyId,
    /// The account pseudonym.
    pub acct: [u8; 16],
    /// Issued at, Unix seconds.
    pub iat: u64,
    /// Expiry, Unix seconds (at most `iat` + 7 days).
    pub exp: u64,
    /// Named limits (tests: names such as `example.limit`).
    pub lim: BTreeMap<String, u64>,
}

impl Claims {
    fn payload(&self) -> Payload {
        Payload {
            v: 1,
            svc: self.svc.as_str().to_owned(),
            sub: self.sub.hex(),
            acct: hex_encode(&self.acct),
            iat: self.iat,
            exp: self.exp,
            lim: Limits(self.lim.clone()),
        }
    }

    /// The claims of a token that parses (signature not checked).
    pub fn of_token(token: &str) -> Option<Self> {
        let (g, p) = format::parse_full(token).ok()?;
        Some(Self {
            svc: g.svc,
            sub: g.sub,
            acct: hex_decode::<16>(&p.acct)?,
            iat: p.iat,
            exp: p.exp,
            lim: p.lim.0,
        })
    }
}

/// A grant signer from a 32-byte Ed25519 seed (throw-away test keys only).
pub struct TestGrantKey {
    pair: Ed25519KeyPair,
}

impl std::fmt::Debug for TestGrantKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestGrantKey")
            .field("public", &b64_encode(&self.public()))
            .finish_non_exhaustive()
    }
}

impl TestGrantKey {
    /// The key of `seed` (RFC 8032 private key).
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            pair: Ed25519KeyPair::from_seed_unchecked(seed)
                .expect("every 32-byte seed is an Ed25519 private key"),
        }
    }

    /// A random key.
    #[must_use]
    pub fn generate() -> Self {
        let seed = hermitty_crypto::random::<32>().unwrap_or_else(|_| {
            // Without a random source a test still gets a working key.
            let t = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            hermitty_crypto::sha256(&t.to_le_bytes())
        });
        Self::from_seed(&seed)
    }

    /// The public key (`GET /v1/grant-key`).
    #[must_use]
    pub fn public(&self) -> [u8; 32] {
        let mut k = [0; 32];
        k.copy_from_slice(self.pair.public_key().as_ref());
        k
    }

    fn sign_bytes(&self, m: &[u8]) -> [u8; 64] {
        let mut s = [0; 64];
        s.copy_from_slice(self.pair.sign(m).as_ref());
        s
    }

    /// An Ed25519 signature over arbitrary bytes (fixtures that must not
    /// verify: a missing context, a missing zero byte).
    #[must_use]
    pub fn sign_message(&self, m: &[u8]) -> [u8; 64] {
        self.sign_bytes(m)
    }

    /// A token for `c`, encoded as the services encode it (`WIRE.md`).
    #[must_use]
    pub fn sign(&self, c: &Claims) -> String {
        format::encode(&c.payload(), |m| self.sign_bytes(m))
    }

    /// A token over arbitrary payload bytes (for fixtures of payloads the
    /// parser must refuse although the signature verifies).
    #[must_use]
    pub fn sign_payload(&self, payload: &[u8]) -> String {
        let first = b64_encode(payload);
        let sig = self.sign_bytes(&format::signed_bytes(&first));
        format!("{first}.{}", b64_encode(&sig))
    }
}

/// One request the fake received, without its credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoggedRequest {
    /// `POST /v1/grant`.
    Grant {
        /// Whether a bearer was presented.
        bearer: bool,
        /// The answer status.
        status: u16,
        /// The subjects as sent (key id, class, platform, install id hex,
        /// name).
        subjects: Vec<LoggedSubject>,
    },
    /// `POST /v1/deny`.
    Deny {
        /// Whether a bearer was presented.
        bearer: bool,
        /// The answer status.
        status: u16,
        /// The subjects.
        subs: Vec<KeyId>,
    },
    /// `GET /v1/grant-key`.
    GrantKey,
    /// Anything else (method and path).
    Other(String),
}

/// A subject of a logged grant request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedSubject {
    /// The subject key's id.
    pub sub: KeyId,
    /// `device` or `daemon`.
    pub class: String,
    /// The platform value.
    pub platform: String,
    /// The install id, 32 hex digits.
    pub install_id: String,
    /// The name, if sent.
    pub name: Option<String>,
}

struct State {
    /// SHA-256 of the credential the `static` mode accepts.
    credential: Option<[u8; 32]>,
    acct: [u8; 16],
    lim: BTreeMap<String, u64>,
    lifetime_s: u64,
    now_s: Option<u64>,
    refusals: BTreeMap<KeyId, (String, String)>,
    faults: VecDeque<(u16, String)>,
    denied: BTreeSet<KeyId>,
    log: Vec<LoggedRequest>,
}

/// The fake grant service: an [`Exchange`] answering `/v1/grant`,
/// `/v1/deny` and `/v1/grant-key` in process.
pub struct FakeGrantService {
    key: TestGrantKey,
    service: Service,
    state: Mutex<State>,
}

impl std::fmt::Debug for FakeGrantService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeGrantService")
            .field("key", &self.key)
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

impl Default for FakeGrantService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantRequestJson {
    v: u64,
    subjects: Vec<SubjectJson>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubjectJson {
    key: String,
    class: String,
    platform: String,
    install_id: String,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DenyJson {
    subs: Vec<String>,
}

fn json(status: u16, body: &serde_json::Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: serde_json::to_vec(body).unwrap_or_default(),
    }
}

fn error(status: u16, code: &str) -> HttpResponse {
    json(status, &serde_json::json!({ "error": code }))
}

/// The platforms of 14.2.
const PLATFORMS: [&str; 5] = ["linux", "windows", "macos", "ios", "android"];

impl FakeGrantService {
    /// A fake with a random grant key, serving [`Service::Relay`], with
    /// the `none` authorizer, `acct` all zeros, no limits and 7-day grants.
    #[must_use]
    pub fn new() -> Self {
        Self::with_key(TestGrantKey::generate())
    }

    /// A fake signing with `key`.
    #[must_use]
    pub fn with_key(key: TestGrantKey) -> Self {
        Self {
            key,
            service: Service::Relay,
            state: Mutex::new(State {
                credential: None,
                acct: [0; 16],
                lim: BTreeMap::new(),
                lifetime_s: MAX_LIFETIME_S,
                now_s: None,
                refusals: BTreeMap::new(),
                faults: VecDeque::new(),
                denied: BTreeSet::new(),
                log: Vec::new(),
            }),
        }
    }

    /// The same fake serving `svc` when the URL names no service.
    #[must_use]
    pub fn with_service(mut self, svc: Service) -> Self {
        self.service = svc;
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Accept only this credential as the bearer (the `static` authorizer).
    pub fn require_credential(&self, credential: &str) {
        self.state().credential = Some(hermitty_crypto::sha256(credential.as_bytes()));
    }

    /// The account pseudonym put into grants.
    pub fn set_acct(&self, acct: [u8; 16]) {
        self.state().acct = acct;
    }

    /// The named limits put into grants.
    pub fn set_limits(&self, lim: BTreeMap<String, u64>) {
        self.state().lim = lim;
    }

    /// The lifetime of new grants (capped at 7 days).
    pub fn set_lifetime_s(&self, s: u64) {
        self.state().lifetime_s = s.min(MAX_LIFETIME_S);
    }

    /// A fixed clock for `iat` (`None`: the system clock).
    pub fn set_now(&self, now_s: Option<u64>) {
        self.state().now_s = now_s;
    }

    /// Refuse `sub` with `code` and `reason` (a per-subject error entry).
    pub fn refuse(&self, sub: KeyId, code: &str, reason: &str) {
        self.state()
            .refusals
            .insert(sub, (code.to_owned(), reason.to_owned()));
    }

    /// Answer the next request with `status` and `{"error": code}`.
    pub fn fail_next(&self, status: u16, code: &str) {
        self.state().faults.push_back((status, code.to_owned()));
    }

    /// The grant key's public half.
    #[must_use]
    pub fn grant_key(&self) -> [u8; 32] {
        self.key.public()
    }

    /// The signing key (to mint further grants in a test).
    #[must_use]
    pub fn key(&self) -> &TestGrantKey {
        &self.key
    }

    /// Whether `token` is a grant this fake signed (parsed and verified).
    #[must_use]
    pub fn verifies(&self, token: &str) -> bool {
        Grant::parse(token).is_ok_and(|g| g.verify(&self.key.public()))
    }

    /// The subjects denied so far.
    #[must_use]
    pub fn denied(&self) -> BTreeSet<KeyId> {
        self.state().denied.clone()
    }

    /// Every request so far.
    #[must_use]
    pub fn log(&self) -> Vec<LoggedRequest> {
        self.state().log.clone()
    }

    /// `401` unless the bearer is right (in `static` mode).
    fn authorised(st: &State, r: &HttpRequest) -> bool {
        let Some(want) = st.credential else {
            return true;
        };
        r.header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|c| hermitty_crypto::ct_eq(&hermitty_crypto::sha256(c.as_bytes()), &want))
    }

    fn now(st: &State) -> u64 {
        st.now_s.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        })
    }

    fn grant(&self, st: &mut State, r: &HttpRequest, svc: Service) -> HttpResponse {
        let bearer = r.header("authorization").is_some();
        let mut logged = Vec::new();
        let answer = (|| {
            if !Self::authorised(st, r) {
                return error(401, "unauthorized");
            }
            if r.body.len() > MAX_BODY || !json_shape_ok(&r.body, 3) {
                return error(400, "bad_request");
            }
            let Ok(q) = serde_json::from_slice::<GrantRequestJson>(&r.body) else {
                return error(400, "bad_request");
            };
            if q.v != 1 || q.subjects.is_empty() || q.subjects.len() > MAX_SUBJECTS {
                return error(400, "bad_request");
            }
            let mut subs = Vec::new();
            for s in &q.subjects {
                let key = b64_decode(&s.key).and_then(|k| PublicKey::from_sec1(&k).ok());
                let ok = key.is_some()
                    && matches!(s.class.as_str(), "device" | "daemon")
                    && PLATFORMS.contains(&s.platform.as_str())
                    && hex_decode::<16>(&s.install_id).is_some()
                    && s.name.as_deref().is_none_or(name_ok);
                let Some(key) = key.filter(|_| ok) else {
                    return error(400, "bad_request");
                };
                let sub = key.key_id();
                if subs.contains(&sub) {
                    return error(400, "bad_request");
                }
                subs.push(sub);
                logged.push(LoggedSubject {
                    sub,
                    class: s.class.clone(),
                    platform: s.platform.clone(),
                    install_id: s.install_id.clone(),
                    name: s.name.clone(),
                });
            }
            let now = Self::now(st);
            let entries: Vec<serde_json::Value> = subs
                .iter()
                .map(|sub| match st.refusals.get(sub) {
                    Some((code, reason)) => serde_json::json!({
                        "sub": sub.hex(), "error": code, "reason": reason,
                    }),
                    None => {
                        let c = Claims {
                            svc,
                            sub: *sub,
                            acct: st.acct,
                            iat: now,
                            exp: now.saturating_add(st.lifetime_s),
                            lim: st.lim.clone(),
                        };
                        serde_json::json!({ "sub": sub.hex(), "grant": self.key.sign(&c) })
                    }
                })
                .collect();
            json(200, &serde_json::json!({ "grants": entries }))
        })();
        st.log.push(LoggedRequest::Grant {
            bearer,
            status: answer.status,
            subjects: logged,
        });
        answer
    }

    fn deny(st: &mut State, r: &HttpRequest) -> HttpResponse {
        let bearer = r.header("authorization").is_some();
        let mut subs = Vec::new();
        let answer = (|| {
            if !Self::authorised(st, r) {
                return error(401, "unauthorized");
            }
            if r.body.len() > MAX_BODY || !json_shape_ok(&r.body, 2) {
                return error(400, "bad_request");
            }
            let Ok(q) = serde_json::from_slice::<DenyJson>(&r.body) else {
                return error(400, "bad_request");
            };
            // 0 to 64 distinct subjects (the Go handler's rule).
            if q.subs.len() > MAX_DENY {
                return error(400, "bad_request");
            }
            for s in &q.subs {
                let Some(id) = hex_decode::<16>(s) else {
                    return error(400, "bad_request");
                };
                if subs.contains(&KeyId(id)) {
                    return error(400, "bad_request");
                }
                subs.push(KeyId(id));
            }
            st.denied.extend(subs.iter().copied());
            HttpResponse {
                status: 204,
                headers: Vec::new(),
                body: Vec::new(),
            }
        })();
        st.log.push(LoggedRequest::Deny {
            bearer,
            status: answer.status,
            subs,
        });
        answer
    }
}

/// The request path of an absolute URL, and the service its first segment
/// names, if any.
fn route(url: &str) -> (&str, Option<Service>) {
    let rest = url.split_once("://").map_or("", |(_, r)| r);
    let path = rest.find('/').map_or("/", |i| &rest[i..]);
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    (path, Service::parse(first))
}

impl Exchange for FakeGrantService {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let mut st = self.state();
        if let Some((status, code)) = st.faults.pop_front() {
            let code = if code_ok(&code) {
                code
            } else {
                "internal".into()
            };
            return Ok(error(status, &code));
        }
        let (path, named) = route(&r.url);
        let svc = named.unwrap_or(self.service);
        let answer = match r.method.as_str() {
            "POST" if path.ends_with(GRANT_PATH) => self.grant(&mut st, &r, svc),
            "POST" if path.ends_with(DENY_PATH) => Self::deny(&mut st, &r),
            "GET" if path.ends_with(GRANT_KEY_PATH) => {
                st.log.push(LoggedRequest::GrantKey);
                json(
                    200,
                    &serde_json::json!({ "key": b64_encode(&self.key.public()) }),
                )
            }
            m => {
                st.log.push(LoggedRequest::Other(format!("{m} {path}")));
                error(404, "not_found")
            }
        };
        Ok(answer)
    }
}
