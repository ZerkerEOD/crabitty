//! The grant fixtures shared with the Go services (spec 27.2.4; format in
//! `WIRE.md` "Shared fixtures"): grant tokens (`grants.json`), request
//! bodies (`requests.json`) and grant-endpoint answers (`answers.json`) in
//! `tests/fixtures/`. The Go `internal/grant` tests read the same files.
//!
//! Tokens are signed by a throw-away Ed25519 test key whose seed is in the
//! file (RFC 8032's first test vector; it signs nothing else). Subject keys
//! are P-256 keys generated once for the fixtures and thrown away (only
//! their public halves are kept).
//!
//! Regenerate with `cargo test -p <this crate> --test fixtures --
//! --ignored write_fixtures` (it rewrites the three files; the grant
//! tokens come out identical, the subject keys new).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hermitty_crypto::{Identity, KeyId, PublicKey};
use hermitty_grant::testing::{Claims, TestGrantKey};
use hermitty_grant::{
    Grant, GrantError, GrantOutcome, Platform, Service, ServiceUrl, Subject, SubjectClass,
    request_grants,
};
use hermitty_relay_client::encoding::{b64_decode, b64_encode, hex_decode, hex_encode};
use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// RFC 8032 section 7.1, test 1: a public test vector, used here as the
/// throw-away fixture grant key.
const SEED_HEX: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
/// Another throw-away key ("signed by another key").
const OTHER_SEED: [u8; 32] = [0x42; 32];
/// The fixtures' clock.
const NOW: u64 = 1_767_225_600;
const DAY: u64 = 24 * 60 * 60;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn read(name: &str) -> String {
    let p = dir().join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn seed() -> [u8; 32] {
    hex_decode::<32>(SEED_HEX).unwrap()
}

// ------------------------------------------------------------------ grants

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GrantFixtures {
    about: String,
    test_key_seed: String,
    grant_key: String,
    now: u64,
    cases: Vec<GrantCase>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GrantCase {
    name: String,
    token: String,
    /// The service a verifier checks for.
    svc: String,
    /// Strict parse succeeds (every rule of WIRE.md).
    parse: bool,
    /// The signature verifies under `grant_key` over the token's first part.
    signature: bool,
    /// parse && signature && svc matches && not expired at `now`.
    valid_at_now: bool,
    /// The claims, when `parse`.
    claims: Option<ClaimsJson>,
    /// Signing `claims` with the fixture key reproduces `token` exactly.
    canonical: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ClaimsJson {
    v: u64,
    svc: String,
    sub: String,
    acct: String,
    iat: u64,
    exp: u64,
    lim: BTreeMap<String, u64>,
}

impl ClaimsJson {
    fn of(c: &Claims) -> Self {
        Self {
            v: 1,
            svc: c.svc.as_str().into(),
            sub: c.sub.hex(),
            acct: hex_encode(&c.acct),
            iat: c.iat,
            exp: c.exp,
            lim: c.lim.clone(),
        }
    }

    fn claims(&self) -> Claims {
        Claims {
            svc: Service::parse(&self.svc).unwrap(),
            sub: KeyId(hex_decode::<16>(&self.sub).unwrap()),
            acct: hex_decode::<16>(&self.acct).unwrap(),
            iat: self.iat,
            exp: self.exp,
            lim: self.lim.clone(),
        }
    }
}

fn verify_signature(token: &str, key: &[u8; 32]) -> bool {
    // The fixtures' `signature` is defined on the raw token (WIRE.md), so a
    // token that does not parse is checked by hand.
    let Some((p, s)) = token.split_once('.') else {
        return false;
    };
    let Some(sig) = b64_decode(s).and_then(|s| <[u8; 64]>::try_from(s).ok()) else {
        return false;
    };
    let mut m = hermitty_brand::GRANT_CONTEXT.as_bytes().to_vec();
    m.push(0);
    m.extend_from_slice(p.as_bytes());
    hermitty_crypto::ed25519_verify(key, &m, &sig)
}

#[test]
fn grant_fixtures_parse_verify_and_reproduce() {
    let f: GrantFixtures = serde_json::from_str(&read("grants.json")).unwrap();
    let key = TestGrantKey::from_seed(&hex_decode::<32>(&f.test_key_seed).unwrap());
    assert_eq!(b64_encode(&key.public()), f.grant_key);
    let grant_key: [u8; 32] = b64_decode(&f.grant_key).unwrap().try_into().unwrap();
    assert!(f.cases.iter().any(|c| c.valid_at_now));
    assert!(f.cases.iter().any(|c| !c.parse && c.signature));
    assert!(f.cases.iter().any(|c| c.parse && !c.signature));
    for c in &f.cases {
        let parsed = Grant::parse(&c.token);
        assert_eq!(parsed.is_ok(), c.parse, "{}: {parsed:?}", c.name);
        assert_eq!(
            verify_signature(&c.token, &grant_key),
            c.signature,
            "{}",
            c.name
        );
        if let Ok(g) = &parsed {
            assert_eq!(g.verify(&grant_key), c.signature, "{}", c.name);
            assert_eq!(g.raw(), c.token);
            let want = c.claims.as_ref().unwrap_or_else(|| panic!("{}", c.name));
            assert_eq!(g.svc.as_str(), want.svc, "{}", c.name);
            assert_eq!(g.sub.hex(), want.sub, "{}", c.name);
            assert_eq!(g.exp_s, want.exp, "{}", c.name);
            let got = ClaimsJson::of(&Claims::of_token(&c.token).unwrap());
            assert_eq!(&got, want, "{}", c.name);
            let valid =
                c.signature && g.svc.as_str() == c.svc && g.exp_s.saturating_add(60) > f.now;
            assert_eq!(valid, c.valid_at_now, "{}", c.name);
        } else {
            assert!(c.claims.is_none(), "{}", c.name);
            assert!(!c.valid_at_now, "{}", c.name);
        }
        if c.canonical {
            let claims = c.claims.as_ref().unwrap().claims();
            assert_eq!(key.sign(&claims), c.token, "{}", c.name);
        }
    }
}

/// Random mutations of the valid fixture tokens never verify (23.2).
#[test]
fn mutated_tokens_never_verify() {
    let f: GrantFixtures = serde_json::from_str(&read("grants.json")).unwrap();
    let key: [u8; 32] = b64_decode(&f.grant_key).unwrap().try_into().unwrap();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.";
    for c in f.cases.iter().filter(|c| c.valid_at_now) {
        for _ in 0..2000 {
            let mut b = c.token.clone().into_bytes();
            for _ in 0..=(next() % 3) {
                let i = (next() % b.len() as u64) as usize;
                match next() % 3 {
                    0 => b[i] = alphabet[(next() % alphabet.len() as u64) as usize],
                    1 => {
                        b.remove(i);
                    }
                    _ => b.insert(i, alphabet[(next() % alphabet.len() as u64) as usize]),
                }
            }
            let Ok(s) = String::from_utf8(b) else {
                continue;
            };
            if s == c.token {
                continue;
            }
            if let Ok(g) = Grant::parse(&s) {
                assert!(!g.verify(&key), "{} mutated to {s} verifies", c.name);
            }
        }
    }
}

// ---------------------------------------------------------------- requests

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RequestFixtures {
    about: String,
    grant: Vec<BodyCase>,
    deny: Vec<BodyCase>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BodyCase {
    name: String,
    body: String,
    valid: bool,
}

/// Records the request and answers 503.
#[derive(Default)]
struct Capture(Mutex<Vec<HttpRequest>>);

impl Exchange for Capture {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.0.lock().unwrap().push(r);
        Ok(HttpResponse {
            status: 503,
            headers: Vec::new(),
            body: br#"{"error":"unavailable"}"#.to_vec(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubjectIn {
    key: String,
    class: String,
    platform: String,
    install_id: String,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantIn {
    v: u64,
    subjects: Vec<SubjectIn>,
}

fn subject_of(s: &SubjectIn) -> Option<Subject> {
    let class = match s.class.as_str() {
        "device" => SubjectClass::Device,
        "daemon" => SubjectClass::Daemon,
        _ => return None,
    };
    let platform = match s.platform.as_str() {
        "linux" => Platform::Linux,
        "windows" => Platform::Windows,
        "macos" => Platform::Macos,
        "ios" => Platform::Ios,
        "android" => Platform::Android,
        _ => return None,
    };
    Some(Subject {
        key: PublicKey::from_sec1(&b64_decode(&s.key)?).ok()?,
        class,
        platform,
        install_id: hex_decode::<16>(&s.install_id)?,
        name: s.name.clone(),
    })
}

fn url() -> ServiceUrl {
    ServiceUrl::parse(
        "https://TESTKEY-fixture@grants.example/base",
        Service::Relay,
    )
    .unwrap()
}

/// The body the client sends for the subjects of `body`, if it sends one.
fn client_body_for(body: &str) -> Option<Vec<u8>> {
    let q: GrantIn = serde_json::from_str(body).ok()?;
    if q.v != 1 {
        return None;
    }
    let subjects: Option<Vec<Subject>> = q.subjects.iter().map(subject_of).collect();
    let ex = Capture::default();
    let r = request_grants(&ex, &url(), &subjects?);
    match r {
        Err(GrantError::Service { status: 503, .. }) => {}
        _ => return None,
    }
    let sent = ex.0.lock().unwrap().pop()?;
    Some(sent.body)
}

#[test]
fn request_fixtures_are_what_the_client_sends() {
    let f: RequestFixtures = serde_json::from_str(&read("requests.json")).unwrap();
    assert!(f.grant.iter().any(|c| c.valid) && f.grant.iter().any(|c| !c.valid));
    for c in &f.grant {
        let sent = client_body_for(&c.body);
        if c.valid {
            assert_eq!(
                sent.as_deref(),
                Some(c.body.as_bytes()),
                "{}: the client sends another body",
                c.name
            );
        } else {
            assert_ne!(sent.as_deref(), Some(c.body.as_bytes()), "{}", c.name);
        }
    }
    for c in &f.deny {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DenyIn {
            subs: Vec<String>,
        }
        let subs: Option<Vec<KeyId>> = serde_json::from_str::<DenyIn>(&c.body).ok().and_then(|d| {
            d.subs
                .iter()
                .map(|s| hex_decode::<16>(s).map(KeyId))
                .collect()
        });
        let ex = Capture::default();
        let sent = subs.and_then(|s| {
            let _ = hermitty_grant::deny(&ex, &url(), &s);
            ex.0.lock().unwrap().pop().map(|r| r.body)
        });
        assert_eq!(
            sent.as_deref() == Some(c.body.as_bytes()),
            c.valid,
            "{}",
            c.name
        );
    }
}

// ----------------------------------------------------------------- answers

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AnswerFixtures {
    about: String,
    grant_key: String,
    /// The P-256 subject keys the answers are for (base64url SEC1).
    subject_keys: Vec<String>,
    cases: Vec<AnswerCase>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AnswerCase {
    name: String,
    /// The service of the request URL.
    svc: String,
    /// Indexes into `subject_keys`, in request order.
    subjects: Vec<usize>,
    status: u16,
    body: String,
    /// What the client makes of it.
    result: AnswerResult,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
enum AnswerResult {
    /// One entry per requested subject, in request order.
    Outcomes(Vec<OutcomeJson>),
    /// The service's error status and code.
    ServiceError { status: u16, code: String },
    /// The answer is refused as malformed.
    Malformed,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct OutcomeJson {
    sub: String,
    /// The grant token, when granted.
    grant: Option<String>,
    /// The code and the reason as kept (sanitised), when refused.
    error: Option<String>,
    reason: Option<String>,
}

struct Canned(u16, Vec<u8>);

impl Exchange for Canned {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        Ok(HttpResponse {
            status: self.0,
            headers: Vec::new(),
            body: self.1.clone(),
        })
    }
}

fn result_of(r: Result<Vec<GrantOutcome>, GrantError>) -> AnswerResult {
    match r {
        Ok(v) => AnswerResult::Outcomes(
            v.into_iter()
                .map(|o| match o {
                    GrantOutcome::Granted(g) => OutcomeJson {
                        sub: g.sub.hex(),
                        grant: Some(g.raw().to_owned()),
                        error: None,
                        reason: None,
                    },
                    GrantOutcome::Refused { sub, code, reason } => OutcomeJson {
                        sub: sub.hex(),
                        grant: None,
                        error: Some(code),
                        reason: Some(reason),
                    },
                })
                .collect(),
        ),
        Err(GrantError::Service { status, code }) => AnswerResult::ServiceError { status, code },
        Err(_) => AnswerResult::Malformed,
    }
}

fn answer_result(keys: &[PublicKey], c: &AnswerCase) -> AnswerResult {
    let subjects: Vec<Subject> = c
        .subjects
        .iter()
        .map(|&i| Subject {
            key: keys[i].clone(),
            class: SubjectClass::Device,
            platform: Platform::Linux,
            install_id: [0x5a; 16],
            name: None,
        })
        .collect();
    let url = ServiceUrl::parse(
        "https://TESTKEY-fixture@grants.example",
        Service::parse(&c.svc).unwrap(),
    )
    .unwrap();
    result_of(request_grants(
        &Canned(c.status, c.body.clone().into_bytes()),
        &url,
        &subjects,
    ))
}

#[test]
fn answer_fixtures_give_the_recorded_results() {
    let f: AnswerFixtures = serde_json::from_str(&read("answers.json")).unwrap();
    let keys: Vec<PublicKey> = f
        .subject_keys
        .iter()
        .map(|k| PublicKey::from_sec1(&b64_decode(k).unwrap()).unwrap())
        .collect();
    let grant_key: [u8; 32] = b64_decode(&f.grant_key).unwrap().try_into().unwrap();
    for c in &f.cases {
        assert_eq!(answer_result(&keys, c), c.result, "{}", c.name);
        if let AnswerResult::Outcomes(o) = &c.result {
            for g in o.iter().filter_map(|o| o.grant.as_deref()) {
                assert!(Grant::parse(g).unwrap().verify(&grant_key), "{}", c.name);
            }
        }
    }
}

// --------------------------------------------------------------- generator

fn token_case(
    name: &str,
    token: String,
    svc: Service,
    claims: Option<&Claims>,
    canonical: bool,
) -> GrantCase {
    let key = TestGrantKey::from_seed(&seed()).public();
    let parsed = Grant::parse(&token);
    let signature = verify_signature(&token, &key);
    let claims_json = parsed
        .as_ref()
        .ok()
        .map(|_| ClaimsJson::of(&Claims::of_token(&token).unwrap()));
    if let (Some(want), Some(got)) = (claims, &claims_json) {
        assert_eq!(&ClaimsJson::of(want), got, "{name}");
    }
    let valid_at_now = parsed
        .as_ref()
        .is_ok_and(|g| signature && g.svc == svc && g.exp_s.saturating_add(60) > NOW);
    GrantCase {
        name: name.into(),
        token,
        svc: svc.as_str().into(),
        parse: parsed.is_ok(),
        signature,
        valid_at_now,
        claims: claims_json,
        canonical,
    }
}

fn base_claims(svc: Service) -> Claims {
    Claims {
        svc,
        sub: KeyId([0x01; 16]),
        acct: [0xa5; 16],
        iat: NOW - 3600,
        exp: NOW - 3600 + 7 * DAY,
        lim: BTreeMap::new(),
    }
}

fn raw_payload(json: &str) -> String {
    TestGrantKey::from_seed(&seed()).sign_payload(json.as_bytes())
}

fn grant_fixtures() -> GrantFixtures {
    let key = TestGrantKey::from_seed(&seed());
    let other = TestGrantKey::from_seed(&OTHER_SEED);
    let mut cases = Vec::new();
    let mut push = |name: &str, token: String, svc, claims: Option<&Claims>, canonical| {
        cases.push(token_case(name, token, svc, claims, canonical));
    };

    let relay = base_claims(Service::Relay);
    push(
        "relay, no limits",
        key.sign(&relay),
        Service::Relay,
        Some(&relay),
        true,
    );

    let mut sync = base_claims(Service::Sync);
    sync.sub = KeyId([0xfe; 16]);
    sync.lim = BTreeMap::from([
        ("example.limit".into(), 5),
        ("example.other".into(), u64::MAX),
        ("example.zero".into(), 0),
    ]);
    push(
        "sync, three limits",
        key.sign(&sync),
        Service::Sync,
        Some(&sync),
        true,
    );

    let mut tunnel = base_claims(Service::Tunnel);
    tunnel.lim = (0..32).map(|i| (format!("example.l{i:02}"), i)).collect();
    push(
        "tunnel, 32 limits",
        key.sign(&tunnel),
        Service::Tunnel,
        Some(&tunnel),
        true,
    );

    push(
        "relay grant checked for sync",
        key.sign(&relay),
        Service::Sync,
        Some(&relay),
        true,
    );

    let mut expired = base_claims(Service::Relay);
    expired.exp = NOW - 3600;
    expired.iat = expired.exp - 7 * DAY;
    push(
        "expired",
        key.sign(&expired),
        Service::Relay,
        Some(&expired),
        true,
    );

    let mut zero = base_claims(Service::Relay);
    zero.acct = [0; 16];
    zero.iat = NOW;
    zero.exp = NOW;
    push(
        "zero lifetime, none authorizer acct",
        key.sign(&zero),
        Service::Relay,
        Some(&zero),
        true,
    );

    let mut long = base_claims(Service::Relay);
    long.exp = long.iat + 7 * DAY + 1;
    push(
        "lifetime over 7 days",
        key.sign(&long),
        Service::Relay,
        None,
        false,
    );

    let mut backwards = base_claims(Service::Relay);
    backwards.exp = backwards.iat - 1;
    push(
        "exp before iat",
        key.sign(&backwards),
        Service::Relay,
        None,
        false,
    );

    let mut toolong = base_claims(Service::Relay);
    toolong.lim = (0..32)
        .map(|i| (format!("example.{}{i:02}", "n".repeat(54)), 1))
        .collect();
    push(
        "over 2048 bytes",
        key.sign(&toolong),
        Service::Relay,
        None,
        false,
    );

    let good = key.sign(&relay);
    let (p, s) = good.split_once('.').unwrap();
    let mut sig = b64_decode(s).unwrap();
    sig[63] ^= 1;
    push(
        "signature bit flipped",
        format!("{p}.{}", b64_encode(&sig)),
        Service::Relay,
        Some(&relay),
        false,
    );
    let mut tampered = relay.clone();
    tampered.exp -= 1;
    let tp = key.sign(&tampered);
    push(
        "payload changed after signing",
        format!("{}.{s}", tp.split_once('.').unwrap().0),
        Service::Relay,
        Some(&tampered),
        false,
    );
    push(
        "signed by another key",
        other.sign(&relay),
        Service::Relay,
        Some(&relay),
        false,
    );
    let no_ctx = key.sign_message(p.as_bytes());
    push(
        "signed without the context",
        format!("{p}.{}", b64_encode(&no_ctx)),
        Service::Relay,
        Some(&relay),
        false,
    );
    let mut m = hermitty_brand::GRANT_CONTEXT.as_bytes().to_vec();
    m.extend_from_slice(p.as_bytes());
    push(
        "signed without the zero byte",
        format!("{p}.{}", b64_encode(&key.sign_message(&m))),
        Service::Relay,
        Some(&relay),
        false,
    );
    push(
        "padded payload",
        format!("{p}=.{s}"),
        Service::Relay,
        None,
        false,
    );
    push(
        "padded signature",
        format!("{p}.{s}="),
        Service::Relay,
        None,
        false,
    );
    push(
        "two dots",
        format!("{p}.{s}.{s}"),
        Service::Relay,
        None,
        false,
    );
    push("no dot", p.to_owned(), Service::Relay, None, false);
    push(
        "standard alphabet",
        format!("+{}.{s}", &p[1..]),
        Service::Relay,
        None,
        false,
    );

    let sub = "01010101010101010101010101010101";
    let acct = "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5";
    let (iat, exp) = (NOW - 3600, NOW - 3600 + 7 * DAY);
    let json = |extra: &str, lim: &str| {
        format!(
            r#"{{"v":1,"svc":"relay","sub":"{sub}","acct":"{acct}","iat":{iat},"exp":{exp},"lim":{lim}{extra}}}"#
        )
    };
    push(
        "whitespace and another field order (not canonical, valid)",
        raw_payload(&format!(
            r#"{{ "lim": {{}}, "exp": {exp}, "iat": {iat}, "acct": "{acct}", "sub": "{sub}", "svc": "relay", "v": 1 }}"#
        )),
        Service::Relay,
        Some(&relay),
        false,
    );
    for (name, j) in [
        ("unknown field", json(r#","x":0"#, "{}")),
        ("field twice", json(r#","v":1"#, "{}")),
        (
            "limit named twice",
            json("", r#"{"example.limit":1,"example.limit":2}"#),
        ),
        ("limits null", json("", "null")),
        ("limits missing", json("", "{}").replace(r#","lim":{}"#, "")),
        ("negative limit", json("", r#"{"example.limit":-1}"#)),
        ("fractional limit", json("", r#"{"example.limit":1.5}"#)),
        ("exponent limit", json("", r#"{"example.limit":1e3}"#)),
        (
            "limit over u64",
            json("", r#"{"example.limit":18446744073709551616}"#),
        ),
        ("limit name uppercase", json("", r#"{"Example.limit":1}"#)),
        (
            "limit name empty label",
            json("", r#"{"example..limit":1}"#),
        ),
        ("limit name hyphen", json("", r#"{"example-limit":1}"#)),
        (
            "limit name over 64 bytes",
            json("", &format!(r#"{{"{}":1}}"#, "n".repeat(65))),
        ),
        ("limit value a string", json("", r#"{"example.limit":"1"}"#)),
        ("version 2", json("", "{}").replace(r#""v":1"#, r#""v":2"#)),
        (
            "service uppercase",
            json("", "{}").replace(r#""relay""#, r#""Relay""#),
        ),
        (
            "service unknown",
            json("", "{}").replace(r#""relay""#, r#""push""#),
        ),
        (
            "subject uppercase hex",
            json("", "{}").replace(sub, &sub.replace('1', "A")),
        ),
        ("subject 30 digits", json("", "{}").replace(sub, &sub[..30])),
        (
            "account 34 digits",
            json("", "{}").replace(acct, &format!("{acct}00")),
        ),
        (
            "iat negative",
            json("", "{}").replace(&format!(r#""iat":{iat}"#), r#""iat":-1"#),
        ),
        ("payload an array", "[1]".to_owned()),
        ("payload not JSON", "v=1".to_owned()),
    ] {
        push(name, raw_payload(&j), Service::Relay, None, false);
    }
    GrantFixtures {
        about: "Grant tokens (supporter-services spec 9.2; WIRE.md of the grant crate). \
                Signed by a throw-away TEST key (test_key_seed is RFC 8032's first test \
                vector; it signs nothing real). Per case: parse = the strict parse of WIRE.md \
                succeeds; signature = Ed25519 under grant_key over GRANT_CONTEXT, 0x00 and the \
                token's first part verifies; valid_at_now = parse and signature and the token's \
                svc equals svc and exp + 60 > now; canonical = signing claims with the test key \
                gives token byte for byte. Limit names are examples, not product limits."
            .into(),
        test_key_seed: SEED_HEX.into(),
        grant_key: b64_encode(&key.public()),
        now: NOW,
        cases,
    }
}

fn subject_json(
    key: &PublicKey,
    class: &str,
    platform: &str,
    id: &str,
    name: Option<&str>,
) -> Value {
    let mut v = serde_json::json!({
        "key": b64_encode(&key.sec1()), "class": class, "platform": platform, "install_id": id,
    });
    if let Some(n) = name {
        v["name"] = n.into();
    }
    v
}

fn request_fixtures(keys: &[PublicKey]) -> RequestFixtures {
    let ids = [
        "00112233445566778899aabbccddeeff",
        "ffeeddccbbaa99887766554433221100",
    ];
    let sec1 = |k: &PublicKey| b64_encode(&k.sec1());
    let body = |subjects: Vec<Value>| {
        serde_json::to_string(&serde_json::json!({ "v": 1, "subjects": subjects })).unwrap()
    };
    let mut grant = Vec::new();
    let valid = |name: &str, subjects: Vec<Subject>| {
        let ex = Capture::default();
        let _ = request_grants(&ex, &url(), &subjects);
        let b = ex.0.lock().unwrap().pop().unwrap().body;
        BodyCase {
            name: name.into(),
            body: String::from_utf8(b).unwrap(),
            valid: true,
        }
    };
    let subj = |k: &PublicKey, class, platform, name: Option<&str>| Subject {
        key: k.clone(),
        class,
        platform,
        install_id: hex_decode::<16>(ids[0]).unwrap(),
        name: name.map(str::to_owned),
    };
    grant.push(valid(
        "one device, no name",
        vec![subj(&keys[0], SubjectClass::Device, Platform::Linux, None)],
    ));
    grant.push(valid(
        "device and daemon, a name with a non-ASCII character and a quote",
        vec![
            subj(
                &keys[0],
                SubjectClass::Device,
                Platform::Windows,
                Some("Ana's laptop \u{e9}\""),
            ),
            Subject {
                install_id: hex_decode::<16>(ids[1]).unwrap(),
                ..subj(&keys[1], SubjectClass::Daemon, Platform::Macos, None)
            },
        ],
    ));
    for p in [Platform::Ios, Platform::Android] {
        grant.push(valid(
            &format!("platform {}", p.as_str()),
            vec![subj(&keys[0], SubjectClass::Device, p, None)],
        ));
    }
    let one = |class: &str, platform: &str, id: &str, name: Option<&str>| {
        body(vec![subject_json(&keys[0], class, platform, id, name)])
    };
    let invalid = [
        ("no subjects", body(vec![])),
        (
            "17 subjects",
            body(
                (0..17)
                    .map(|_| subject_json(&keys[0], "device", "linux", ids[0], None))
                    .collect(),
            ),
        ),
        (
            "a subject twice",
            body(vec![
                subject_json(&keys[0], "device", "linux", ids[0], None),
                subject_json(&keys[0], "daemon", "linux", ids[1], None),
            ]),
        ),
        (
            "version 2",
            one("device", "linux", ids[0], None).replace(r#""v":1"#, r#""v":2"#),
        ),
        (
            "unknown field",
            one("device", "linux", ids[0], None).replace(r#""v":1"#, r#""v":1,"x":1"#),
        ),
        ("class phone", one("phone", "linux", ids[0], None)),
        ("platform other", one("device", "other", ids[0], None)),
        ("platform uppercase", one("device", "Linux", ids[0], None)),
        (
            "install id uppercase",
            one("device", "linux", &ids[0].to_uppercase(), None),
        ),
        (
            "install id 30 digits",
            one("device", "linux", &ids[0][..30], None),
        ),
        (
            "name over 64 bytes",
            one("device", "linux", ids[0], Some(&"n".repeat(65))),
        ),
        (
            "name with a control character",
            one("device", "linux", ids[0], Some("a\nb")),
        ),
        (
            "name with a bidirectional override",
            one("device", "linux", ids[0], Some("a\u{202e}b")),
        ),
        ("name empty", one("device", "linux", ids[0], Some(""))),
        (
            "key compressed",
            one("device", "linux", ids[0], None).replace(&sec1(&keys[0]), &{
                let mut c = keys[0].sec1()[..33].to_vec();
                c[0] = 0x02;
                b64_encode(&c)
            }),
        ),
        (
            "key not on the curve",
            one("device", "linux", ids[0], None).replace(&sec1(&keys[0]), &{
                let mut c = [0u8; 65];
                c[0] = 0x04;
                b64_encode(&c)
            }),
        ),
        (
            "key padded",
            one("device", "linux", ids[0], None)
                .replace(&sec1(&keys[0]), &format!("{}=", sec1(&keys[0]))),
        ),
    ];
    for (name, b) in invalid {
        grant.push(BodyCase {
            name: name.into(),
            body: b,
            valid: false,
        });
    }
    let sub = |b: u8| hex_encode(&[b; 16]);
    let mut deny = Vec::new();
    {
        let ex = Capture::default();
        let subs = [KeyId([0x01; 16]), KeyId([0xab; 16])];
        hermitty_grant::deny(&ex, &url(), &subs).ok();
        deny.push(BodyCase {
            name: "two subjects".into(),
            body: String::from_utf8(ex.0.lock().unwrap().pop().unwrap().body).unwrap(),
            valid: true,
        });
        let ex = Capture::default();
        let subs: Vec<KeyId> = (0..64).map(|i| KeyId([i; 16])).collect();
        hermitty_grant::deny(&ex, &url(), &subs).ok();
        deny.push(BodyCase {
            name: "64 subjects".into(),
            body: String::from_utf8(ex.0.lock().unwrap().pop().unwrap().body).unwrap(),
            valid: true,
        });
    }
    let subs65: Vec<String> = (0..65u8).map(sub).collect();
    for (name, b) in [
        ("no subjects", r#"{"subs":[]}"#.to_owned()),
        (
            "65 subjects",
            serde_json::json!({ "subs": subs65 }).to_string(),
        ),
        (
            "uppercase hex",
            format!(r#"{{"subs":["{}"]}}"#, sub(0xab).to_uppercase()),
        ),
        (
            "unknown field",
            format!(r#"{{"subs":["{}"],"x":1}}"#, sub(1)),
        ),
        ("not a list", format!(r#"{{"subs":"{}"}}"#, sub(1))),
    ] {
        deny.push(BodyCase {
            name: name.into(),
            body: b,
            valid: false,
        });
    }
    RequestFixtures {
        about: "Grant service request bodies (supporter-services spec 9.3; WIRE.md of the \
                grant crate), POST /v1/grant (grant) and POST /v1/deny (deny). valid = exactly \
                the bytes the client sends for these subjects (the handler accepts them); \
                invalid = the handler answers 400 bad_request. Subject keys are P-256 keys \
                generated for the fixtures and thrown away."
            .into(),
        grant,
        deny,
    }
}

fn answer_fixtures(keys: &[PublicKey]) -> AnswerFixtures {
    let key = TestGrantKey::from_seed(&seed());
    let ids: Vec<KeyId> = keys.iter().map(PublicKey::key_id).collect();
    let grant = |i: usize, svc: Service| {
        key.sign(&Claims {
            svc,
            sub: ids[i],
            ..base_claims(svc)
        })
    };
    let ok = |i: usize, svc| serde_json::json!({ "sub": ids[i].hex(), "grant": grant(i, svc) });
    let refused = |i: usize, code: &str, reason: &str| serde_json::json!({ "sub": ids[i].hex(), "error": code, "reason": reason });
    let body = |entries: Vec<Value>| serde_json::json!({ "grants": entries }).to_string();
    let relay = Service::Relay;
    let mut cases: Vec<(&str, Service, Vec<usize>, u16, String)> = vec![
        ("one granted", relay, vec![0], 200, body(vec![ok(0, relay)])),
        (
            "two granted, answered in reverse order",
            Service::Tunnel,
            vec![0, 1],
            200,
            body(vec![ok(1, Service::Tunnel), ok(0, Service::Tunnel)]),
        ),
        (
            "one granted, one refused",
            Service::Sync,
            vec![0, 1],
            200,
            body(vec![
                ok(0, Service::Sync),
                refused(1, "not_entitled", "example reason"),
            ]),
        ),
        (
            "refused, reason sanitised",
            relay,
            vec![0],
            200,
            body(vec![refused(
                0,
                "limited",
                " too\nmany\u{202e} devices of this class ",
            )]),
        ),
        (
            "refused, reason over 256 bytes cut",
            relay,
            vec![0],
            200,
            body(vec![refused(0, "unavailable", &"r".repeat(300))]),
        ),
        (
            "refused without a reason",
            relay,
            vec![0],
            200,
            body(vec![
                serde_json::json!({ "sub": ids[0].hex(), "error": "internal" }),
            ]),
        ),
        (
            "401 unauthorized",
            relay,
            vec![0],
            401,
            r#"{"error":"unauthorized"}"#.into(),
        ),
        (
            "400 bad_request",
            relay,
            vec![0],
            400,
            r#"{"error":"bad_request"}"#.into(),
        ),
        (
            "429 limited",
            relay,
            vec![0],
            429,
            r#"{"error":"limited"}"#.into(),
        ),
        (
            "503 with an HTML body",
            relay,
            vec![0],
            503,
            "<html>unavailable</html>".into(),
        ),
        (
            "500 with another field",
            relay,
            vec![0],
            500,
            r#"{"error":"internal","detail":"x"}"#.into(),
        ),
        ("302 redirect", relay, vec![0], 302, String::new()),
        ("204 instead of 200", relay, vec![0], 204, String::new()),
        (
            "grant for another service",
            relay,
            vec![0],
            200,
            body(vec![ok(0, Service::Sync)]),
        ),
        (
            "grant for another subject",
            relay,
            vec![0],
            200,
            body(vec![
                serde_json::json!({ "sub": ids[0].hex(), "grant": grant(1, relay) }),
            ]),
        ),
        (
            "unrequested subject",
            relay,
            vec![0],
            200,
            body(vec![ok(1, relay)]),
        ),
        (
            "a subject missing",
            relay,
            vec![0, 1],
            200,
            body(vec![ok(0, relay)]),
        ),
        (
            "a subject twice",
            relay,
            vec![0, 1],
            200,
            body(vec![ok(0, relay), ok(0, relay)]),
        ),
        (
            "extra entry",
            relay,
            vec![0],
            200,
            body(vec![ok(0, relay), ok(1, relay)]),
        ),
        (
            "grant and error in one entry",
            relay,
            vec![0],
            200,
            body(vec![
                serde_json::json!({ "sub": ids[0].hex(), "grant": grant(0, relay), "error": "limited" }),
            ]),
        ),
        (
            "reason without error",
            relay,
            vec![0],
            200,
            body(vec![
                serde_json::json!({ "sub": ids[0].hex(), "grant": grant(0, relay), "reason": "x" }),
            ]),
        ),
        (
            "neither grant nor error",
            relay,
            vec![0],
            200,
            body(vec![serde_json::json!({ "sub": ids[0].hex() })]),
        ),
        (
            "error code uppercase",
            relay,
            vec![0],
            200,
            body(vec![refused(0, "Limited", "x")]),
        ),
        (
            "unknown field",
            relay,
            vec![0],
            200,
            body(vec![ok(0, relay)]).replacen('{', r#"{"x":1,"#, 1),
        ),
        (
            "grant malformed",
            relay,
            vec![0],
            200,
            body(vec![
                serde_json::json!({ "sub": ids[0].hex(), "grant": "x.y" }),
            ]),
        ),
        (
            "subject uppercase hex",
            relay,
            vec![0],
            200,
            body(vec![
                serde_json::json!({ "sub": ids[0].hex().to_uppercase(), "grant": grant(0, relay) }),
            ]),
        ),
        ("not an object", relay, vec![0], 200, "[]".into()),
        (
            "over 16 KiB",
            relay,
            vec![0],
            200,
            body(vec![ok(0, relay)]).replacen('{', &format!("{}{{", " ".repeat(16 << 10)), 1),
        ),
    ];
    let keys_b64 = keys.iter().map(|k| b64_encode(&k.sec1())).collect();
    let cases = cases
        .drain(..)
        .map(|(name, svc, subjects, status, body)| {
            let mut c = AnswerCase {
                name: name.into(),
                svc: svc.as_str().into(),
                subjects,
                status,
                body,
                result: AnswerResult::Malformed,
            };
            c.result = answer_result(keys, &c);
            c
        })
        .collect();
    AnswerFixtures {
        about: "Answers of POST /v1/grant (supporter-services spec 9.3; WIRE.md of the grant \
                crate) and what the client makes of each: outcomes (one per requested subject, \
                in request order; error reasons as kept after sanitising), service_error \
                (status and code; unknown when the body is not a well-formed error object) or \
                malformed (the whole answer refused). Grants are signed by the throw-away TEST \
                key of grants.json; subject keys were generated for the fixtures and thrown away."
            .into(),
        grant_key: b64_encode(&key.public()),
        subject_keys: keys_b64,
        cases,
    }
}

fn pretty<T: Serialize>(v: &T) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap();
    s.push('\n');
    s
}

#[test]
#[ignore = "rewrites tests/fixtures/*.json"]
fn write_fixtures() {
    let keys: Vec<PublicKey> = (0..2)
        .map(|_| Identity::generate().unwrap().public())
        .collect();
    std::fs::write(dir().join("grants.json"), pretty(&grant_fixtures())).unwrap();
    std::fs::write(
        dir().join("requests.json"),
        pretty(&request_fixtures(&keys)),
    )
    .unwrap();
    std::fs::write(dir().join("answers.json"), pretty(&answer_fixtures(&keys))).unwrap();
}

/// The committed grant tokens are what the generator makes (Ed25519 is
/// deterministic), so the file cannot drift from the code.
#[test]
fn grant_fixtures_are_current() {
    let want = pretty(&grant_fixtures());
    assert_eq!(read("grants.json"), want, "rerun write_fixtures");
}
