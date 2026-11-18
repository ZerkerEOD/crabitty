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

/// The shape both repositories use (the Go `testdata/grants.json` too).
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GrantFixtures {
    about: String,
    /// base64url of the 32-byte Ed25519 seed of the throw-away test key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_seed: Option<String>,
    /// base64url of the 32-byte public key.
    public_key: String,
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
    /// Full verification at `now` for `svc`: parses, the signature under
    /// `public_key`, `svc`, `exp + 60 ≥ now` and `iat ≤ now + 60`.
    valid: bool,
    /// The outer form and the strict payload only (every rule of WIRE.md 1).
    parses: bool,
    /// The claims, when `parses`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claims: Option<ClaimsJson>,
}

/// Full verification as the services do it (WIRE.md 1), from the client's
/// parse and signature check.
fn verifies_at(token: &str, key: &[u8; 32], svc: &str, now: u64) -> bool {
    Grant::parse(token).is_ok_and(|g| {
        let c = Claims::of_token(token).unwrap();
        g.verify(key)
            && g.svc.as_str() == svc
            && c.exp.saturating_add(60) >= now
            && c.iat <= now.saturating_add(60)
    })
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

/// Every case of a grant vector file against this crate: `parses` is the
/// client's strict parse, `valid` the full verification; the claims are
/// what the parse reads. Returns the disagreements.
fn check_grant_file(f: &GrantFixtures) -> Vec<String> {
    let key: [u8; 32] = b64_decode(&f.public_key).unwrap().try_into().unwrap();
    if let Some(seed) = &f.test_seed {
        let seed: [u8; 32] = b64_decode(seed).unwrap().try_into().unwrap();
        assert_eq!(TestGrantKey::from_seed(&seed).public(), key, "test_seed");
    }
    let mut bad = Vec::new();
    for c in &f.cases {
        let parsed = Grant::parse(&c.token);
        if parsed.is_ok() != c.parses {
            bad.push(format!("{}: parses {} here", c.name, parsed.is_ok()));
        }
        let valid = verifies_at(&c.token, &key, &c.svc, f.now);
        if valid != c.valid {
            bad.push(format!("{}: valid {valid} here", c.name));
        }
        if let (Ok(g), Some(want)) = (&parsed, &c.claims) {
            let got = ClaimsJson::of(&Claims::of_token(&c.token).unwrap());
            if &got != want || g.sub.hex() != want.sub || g.exp_s != want.exp {
                bad.push(format!("{}: claims {got:?} here", c.name));
            }
        }
        if c.claims.is_some() != c.parses {
            bad.push(format!(
                "{}: claims present without parses or missing",
                c.name
            ));
        }
    }
    bad
}

#[test]
fn grant_fixtures_parse_verify_and_reproduce() {
    let f: GrantFixtures = serde_json::from_str(&read("grants.json")).unwrap();
    assert!(f.cases.iter().any(|c| c.valid));
    assert!(f.cases.iter().any(|c| c.parses && !c.valid));
    assert!(f.cases.iter().any(|c| !c.parses));
    let bad = check_grant_file(&f);
    assert!(bad.is_empty(), "{bad:#?}");
    // Tokens signed from their claims are byte-identical to what the
    // services' canonical encoding gives (WIRE.md 1): every valid case but
    // the one written with whitespace on purpose.
    let key = TestGrantKey::from_seed(&seed());
    let canonical = f
        .cases
        .iter()
        .filter(|c| c.valid)
        .filter(|c| key.sign(&c.claims.as_ref().unwrap().claims()) == c.token)
        .count();
    assert_eq!(canonical, f.cases.iter().filter(|c| c.valid).count() - 1);
}

/// The services checkout (`<ENV_PREFIX>_SERVICES_REPO`, else a
/// `<DIR_NAME>-services` directory beside an ancestor of this crate), as
/// the Phase 5 relay sample test finds it.
fn go_testdata(name: &str) -> Option<PathBuf> {
    let rel = Path::new("internal")
        .join("grant")
        .join("testdata")
        .join(name);
    let var = format!("{}_SERVICES_REPO", hermitty_brand::ENV_PREFIX);
    if let Some(repo) = std::env::var_os(&var) {
        return Some(PathBuf::from(repo).join(&rel)).filter(|p| p.is_file());
    }
    let dir = format!("{}-services", hermitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir).join(&rel))
        .find(|p| p.is_file())
}

fn skip(name: &str) {
    let why = format!(
        "the Go grant vectors ({name}) were not found next to this checkout \
         (set {}_SERVICES_REPO to the services repository to cross-verify)",
        hermitty_brand::ENV_PREFIX
    );
    eprintln!("skipping: {why}");
    log_skip(&format!("grant fixtures: Go {name}"), &why);
}

/// Records a skip in the gate's skip log (`<ENV_PREFIX>_TEST_SKIP_LOG`,
/// `scripts/phase5/gate-skips.sh`; the same format as
/// `hermitty_sessiond::testing::skip`), so a gate run without the services
/// checkout lists this test instead of passing it silently.
fn log_skip(test: &str, why: &str) {
    if let Some(p) = std::env::var_os(format!("{}_TEST_SKIP_LOG", hermitty_brand::ENV_PREFIX)) {
        use std::io::Write as _;
        let line = format!("{test}\t{}\n", why.replace(['\n', '\t'], " "));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}


/// The Go service's grant vectors agree with this crate's parse and
/// verification, case by case.
#[test]
fn go_grant_vectors_agree_when_present() {
    let Some(p) = go_testdata("grants.json") else {
        return skip("grants.json");
    };
    let f: GrantFixtures = serde_json::from_str(&std::fs::read_to_string(&p).unwrap())
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    assert!(!f.cases.is_empty());
    let bad = check_grant_file(&f);
    assert!(bad.is_empty(), "the Go vectors disagree: {bad:#?}");
}

/// Random mutations of the valid fixture tokens never verify (23.2).
#[test]
fn mutated_tokens_never_verify() {
    let f: GrantFixtures = serde_json::from_str(&read("grants.json")).unwrap();
    let key: [u8; 32] = b64_decode(&f.public_key).unwrap().try_into().unwrap();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.";
    for c in f.cases.iter().filter(|c| c.valid) {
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

/// The shape both repositories use (the Go `testdata/requests.json` too).
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RequestFixtures {
    about: String,
    cases: Vec<BodyCase>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BodyCase {
    name: String,
    /// `grant` (`POST /v1/grant`) or `deny` (`POST /v1/deny`).
    endpoint: String,
    body: String,
    /// The service accepts the body.
    valid: bool,
    /// The subject ids, when valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subs: Option<Vec<String>>,
}

/// What the in-process fake (which follows the handler's rules) answers a
/// body: its status, and the subjects it logged.
fn fake_takes(c: &BodyCase) -> (u16, Vec<String>) {
    use hermitty_grant::testing::{FakeGrantService, LoggedRequest};
    let fake = FakeGrantService::new();
    let r = HttpRequest {
        method: "POST".into(),
        url: format!("https://grants.example/v1/{}", c.endpoint),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: c.body.clone().into_bytes(),
    };
    let status = fake.exchange(r).unwrap().status;
    let subs = match fake.log().pop() {
        Some(LoggedRequest::Grant { subjects, .. }) => {
            subjects.iter().map(|s| s.sub.hex()).collect()
        }
        Some(LoggedRequest::Deny { subs, .. }) => subs.iter().map(KeyId::hex).collect(),
        _ => Vec::new(),
    };
    (status, subs)
}

/// Every case of a request vector file against the fake's handler rules.
/// Returns the disagreements.
fn check_request_file(f: &RequestFixtures) -> Vec<String> {
    let mut bad = Vec::new();
    for c in &f.cases {
        assert!(
            matches!(c.endpoint.as_str(), "grant" | "deny"),
            "{}",
            c.name
        );
        let (status, subs) = fake_takes(c);
        let accepted = matches!(status, 200 | 204);
        if accepted != c.valid {
            bad.push(format!("{} ({}): status {status} here", c.name, c.endpoint));
        }
        if c.valid && accepted && c.subs.as_ref().is_some_and(|s| *s != subs) {
            bad.push(format!("{}: subjects {subs:?} here", c.name));
        }
    }
    bad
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

/// The deny body the client sends for the subjects of `body`, if any.
fn client_deny_body_for(body: &str) -> Option<Vec<u8>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DenyIn {
        subs: Vec<String>,
    }
    let d: DenyIn = serde_json::from_str(body).ok()?;
    let subs: Vec<KeyId> = d
        .subs
        .iter()
        .map(|s| hex_decode::<16>(s).map(KeyId))
        .collect::<Option<_>>()?;
    let ex = Capture::default();
    let _ = hermitty_grant::deny(&ex, &url(), &subs);
    ex.0.lock().unwrap().pop().map(|r| r.body)
}

#[test]
fn request_fixtures_match_the_client_and_the_handler_rules() {
    let f: RequestFixtures = serde_json::from_str(&read("requests.json")).unwrap();
    assert!(f.cases.iter().any(|c| c.valid) && f.cases.iter().any(|c| !c.valid));
    let bad = check_request_file(&f);
    assert!(bad.is_empty(), "{bad:#?}");
    for c in &f.cases {
        let sent = match c.endpoint.as_str() {
            "grant" => client_body_for(&c.body),
            _ => client_deny_body_for(&c.body),
        };
        let empty_deny = c.endpoint == "deny" && c.subs.as_ref().is_some_and(Vec::is_empty);
        if c.valid && !empty_deny {
            assert_eq!(
                sent.as_deref(),
                Some(c.body.as_bytes()),
                "{}: the client sends another body",
                c.name
            );
        } else {
            // Invalid bodies, and an empty deny list, are never sent.
            assert_ne!(sent.as_deref(), Some(c.body.as_bytes()), "{}", c.name);
        }
    }
}

/// Known disagreements with the Go handler, each reported rather than
/// bent: (case name, why). Empty when both sides agree.
const GO_REQUEST_DISAGREEMENTS: &[(&str, &str)] = &[(
    "a device with a name and a daemon (grant)",
    "its daemon subject has platform \"other\": the Go handler accepts it, this crate refuses \
     it (spec 14.2 lists linux, windows, macos, ios, android; the client never sends other); \
     open for the integration owner",
)];

/// The Go service's request vectors agree with the handler rules this
/// crate's fake follows (and so with the client, which sends only bodies
/// the fake accepts).
#[test]
fn go_request_vectors_agree_when_present() {
    let Some(p) = go_testdata("requests.json") else {
        return skip("requests.json");
    };
    let f: RequestFixtures = serde_json::from_str(&std::fs::read_to_string(&p).unwrap())
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    assert!(!f.cases.is_empty());
    for (name, why) in GO_REQUEST_DISAGREEMENTS {
        eprintln!("known disagreement with the Go vectors: {name}: {why}");
    }
    let bad: Vec<String> = check_request_file(&f)
        .into_iter()
        .filter(|b| {
            !GO_REQUEST_DISAGREEMENTS
                .iter()
                .any(|(n, _)| b.starts_with(n))
        })
        .collect();
    assert!(bad.is_empty(), "the Go vectors disagree: {bad:#?}");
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
    let key = TestGrantKey::from_seed(&seed());
    let parsed = Grant::parse(&token);
    let claims_json = parsed
        .as_ref()
        .ok()
        .map(|_| ClaimsJson::of(&Claims::of_token(&token).unwrap()));
    if let (Some(want), Some(got)) = (claims, &claims_json) {
        assert_eq!(&ClaimsJson::of(want), got, "{name}");
    }
    if canonical {
        assert_eq!(key.sign(claims.unwrap()), token, "{name}");
    }
    GrantCase {
        name: name.into(),
        valid: verifies_at(&token, &key.public(), svc.as_str(), NOW),
        token,
        svc: svc.as_str().into(),
        parses: parsed.is_ok(),
        claims: claims_json,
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

    for (name, exp_ago, iat_ahead) in [
        ("expired 60 s ago (inside the skew)", 60, None),
        ("expired 61 s ago", 61, None),
        ("issued 60 s ahead (inside the skew)", 0, Some(60)),
        ("issued 61 s ahead", 0, Some(61)),
    ] {
        let mut c = base_claims(Service::Relay);
        if let Some(a) = iat_ahead {
            c.iat = NOW + a;
            c.exp = c.iat + DAY;
        } else {
            c.exp = NOW - exp_ago;
            c.iat = c.exp - DAY;
        }
        push(name, key.sign(&c), Service::Relay, Some(&c), true);
    }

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
            "limit name label starting with a digit",
            json("", r#"{"example.1x":1}"#),
        ),
        (
            "exp over 2^63 - 1",
            json("", "{}")
                .replace(&format!(r#""iat":{iat}"#), r#""iat":9223372036854775807"#)
                .replace(&format!(r#""exp":{exp}"#), r#""exp":9223372036854775808"#),
        ),
        (
            "iat with a leading zero",
            json("", "{}").replace(&format!(r#""iat":{iat}"#), &format!(r#""iat":0{iat}"#)),
        ),
        ("trailing data", format!("{}x", json("", "{}"))),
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
        about: "Grant tokens (supporter-services spec 9.2; WIRE.md of the grant crate), \
                generated by the client crate and verified by both sides. test_seed is a \
                throw-away Ed25519 TEST key (RFC 8032's first test vector; it signs nothing \
                real). valid: full verification at now for svc (signature under public_key, \
                strict payload, svc, exp + 60 >= now, iat <= now + 60); parses: outer form and \
                strict payload only; claims: when it parses. Every valid case except the one \
                named 'not canonical' is byte-identical to signing its claims. Limit names are \
                examples, not product limits."
            .into(),
        test_seed: Some(b64_encode(&seed())),
        public_key: b64_encode(&key.public()),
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
            endpoint: "grant".into(),
            body: String::from_utf8(b).unwrap(),
            valid: true,
            subs: Some(subjects.iter().map(|s| s.key.key_id().hex()).collect()),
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
        ("platform uppercase", one("device", "Linux", ids[0], None)),
        ("platform unknown", one("device", "plan9", ids[0], None)),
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
            endpoint: "grant".into(),
            body: b,
            valid: false,
            subs: None,
        });
    }
    let sub = |b: u8| hex_encode(&[b; 16]);
    let mut deny = Vec::new();
    for (name, subs) in [
        ("two subjects", vec![KeyId([0x01; 16]), KeyId([0xab; 16])]),
        ("64 subjects", (0..64).map(|i| KeyId([i; 16])).collect()),
    ] {
        let ex = Capture::default();
        hermitty_grant::deny(&ex, &url(), &subs).ok();
        deny.push(BodyCase {
            name: name.into(),
            endpoint: "deny".into(),
            body: String::from_utf8(ex.0.lock().unwrap().pop().unwrap().body).unwrap(),
            valid: true,
            subs: Some(subs.iter().map(KeyId::hex).collect()),
        });
    }
    deny.push(BodyCase {
        name: "no subjects (accepted; the client sends nothing)".into(),
        endpoint: "deny".into(),
        body: r#"{"subs":[]}"#.into(),
        valid: true,
        subs: Some(Vec::new()),
    });
    let subs65: Vec<String> = (0..65u8).map(sub).collect();
    for (name, b) in [
        (
            "a subject twice",
            format!(r#"{{"subs":["{}","{}"]}}"#, sub(1), sub(1)),
        ),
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
            endpoint: "deny".into(),
            body: b,
            valid: false,
            subs: None,
        });
    }
    grant.extend(deny);
    RequestFixtures {
        about: "Grant service request bodies (supporter-services spec 9.3; WIRE.md of the \
                grant crate), generated by the client crate; endpoint grant is POST /v1/grant, \
                deny is POST /v1/deny. valid: the service accepts the body (400 bad_request \
                otherwise); every valid body but the empty deny list is exactly what the \
                client sends; subs: the subject ids (first 16 bytes of SHA-256 of the SEC1 \
                point) when valid. Subject keys are throw-away P-256 test keys."
            .into(),
        cases: grant,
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
