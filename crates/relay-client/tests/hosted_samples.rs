//! Shared vectors of the hosted relay additions (supporter-services spec
//! 10.1, 10.3, 27.2.4; formats in this crate's `WIRE.md`), for the Go
//! relay to verify at the next integration pass:
//!
//! - `fixtures/push_vectors.json`: `K_push`, `K_collapse` and collapse ids
//!   for fixed `K_notify` values, sealed payloads for fixed keys, push ids
//!   and nonces (deterministic), and sealed blobs a device must refuse.
//! - `fixtures/hosted_samples.json`: grants from a fixed grant key, grant
//!   enrolment requests (proof bytes and a `pop` to verify), the signed
//!   requests of renewal and push (signatures to verify: ECDSA is
//!   randomised, so no test compares signature bytes), and answer
//!   samples with whether this client accepts them.
//!
//! Every key in them is a throw-away fixture key, marked so in the files.
//! Regenerate both (new random signatures) with
//! `cargo test -p <crate> --test hosted_samples -- --ignored --nocapture print_fixtures`
//! and copy the printed files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crabitty_crypto::{Identity, PublicKey, context, verify};
use crabitty_grant::Service;
use crabitty_grant::testing::{Claims, TestGrantKey};
use crabitty_relay_client::answers::{
    ErrorCode, error_code, parse_enroll, parse_inbox, parse_push_registration,
};
use crabitty_relay_client::encoding::{
    b64_decode, b64_decode_len, b64_encode, hex_decode, hex_encode,
};
use crabitty_relay_client::push::{push_aad, seal_push_with_nonce};
use crabitty_relay_client::{
    ManualClock, PushPayload, PushProvider, PushToken, RelayUrl, Sequencer, SignedBy, collapse_id,
    enroll_proof_bytes, grant_header_name, header_names, k_collapse, k_push, open_push,
    public_key_header_name, signed_bytes,
};
use serde::{Deserialize, Serialize};

const WARNING: &str = "every key, seed and nonce in this file is a throw-away test fixture: never use one for anything else";
const GENERATOR: &str = "relay-client crate (Rust, aws-lc-rs)";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex");
    s.as_bytes()
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}

fn h32(s: &str) -> [u8; 32] {
    hex_decode::<32>(s).unwrap()
}

// ------------------------------------------------------------------ push vectors

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PushVectors {
    format: String,
    generator: String,
    warning: String,
    contexts: PushContexts,
    keys: Vec<KeyCase>,
    collapse_ids: Vec<CollapseCase>,
    payloads: Vec<PayloadCase>,
    refused: Vec<RefusedCase>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PushContexts {
    push_key: String,
    push_collapse: String,
    push_aad: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyCase {
    k_notify: String,
    k_push: String,
    k_collapse: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CollapseCase {
    k_notify: String,
    session_id: String,
    collapse_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadFields {
    id: String,
    kind: String,
    session: String,
    title: String,
    at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadCase {
    k_notify: String,
    k_push: String,
    push_id: String,
    nonce: String,
    aad: String,
    payload: PayloadFields,
    plaintext: String,
    sealed: String,
    send_body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefusedCase {
    reason: String,
    k_push: String,
    push_id: String,
    sealed: String,
}

const NOTIFY_KEYS: [&str; 3] = [
    "0000000000000000000000000000000000000000000000000000000000000000",
    "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
];

const SESSIONS: [&str; 4] = [
    "",
    "s1",
    "build/\u{fc}",
    "0123456789012345678901234567890123456789012345678901234567890123",
];

fn payload_inputs() -> Vec<(usize, [u8; 16], [u8; 12], PushPayload)> {
    vec![
        (
            0,
            [0; 16],
            [0; 12],
            PushPayload::new(
                "01KAB3CDEFGHJKMNPQRSTVWXYZ",
                "command.finished",
                "build",
                "make finished",
                1_800_000_000_000,
            )
            .unwrap(),
        ),
        (
            1,
            hex_decode::<16>("0123456789abcdef0123456789abcdef").unwrap(),
            core::array::from_fn(|i| 0xa0 + i as u8),
            PushPayload::new(
                "7ZZZZZZZZZZZZZZZZZZZZZZZZZ",
                "plugin:agents/needs-input",
                "w\u{f6}rk \"main\"",
                "Agent wants input \u{2014} \u{1f916}",
                0,
            )
            .unwrap(),
        ),
        (
            2,
            [0xff; 16],
            [0xff; 12],
            PushPayload::new(
                "00000000000000000000000000",
                &"k".repeat(64),
                &"\"".repeat(64),
                &"\\".repeat(80),
                u64::MAX,
            )
            .unwrap(),
        ),
    ]
}

fn push_vectors() -> PushVectors {
    let keys = NOTIFY_KEYS
        .iter()
        .map(|k| {
            let n = h32(k);
            KeyCase {
                k_notify: (*k).into(),
                k_push: hex_encode(&k_push(&n)),
                k_collapse: hex_encode(&k_collapse(&n)),
            }
        })
        .collect();
    let mut collapse_ids = Vec::new();
    for k in NOTIFY_KEYS {
        for s in SESSIONS {
            collapse_ids.push(CollapseCase {
                k_notify: k.into(),
                session_id: s.into(),
                collapse_id: hex_encode(&collapse_id(&h32(k), s)),
            });
        }
    }
    let mut payloads = Vec::new();
    for (ki, push_id, nonce, p) in payload_inputs() {
        let n = h32(NOTIFY_KEYS[ki]);
        let kp = k_push(&n);
        let sealed = seal_push_with_nonce(&kp, &nonce, &push_id, &p).unwrap();
        let collapse = collapse_id(&n, &p.session);
        payloads.push(PayloadCase {
            k_notify: NOTIFY_KEYS[ki].into(),
            k_push: hex_encode(&kp),
            push_id: hex_encode(&push_id),
            nonce: hex_encode(&nonce),
            aad: hex_encode(&push_aad(&push_id)),
            payload: PayloadFields {
                id: p.id.clone(),
                kind: p.kind.clone(),
                session: p.session.clone(),
                title: p.title.clone(),
                at_ms: p.at_ms,
            },
            plaintext: String::from_utf8(p.to_json().unwrap().to_vec()).unwrap(),
            sealed: b64_encode(&sealed),
            send_body: format!(
                r#"{{"sealed":"{}","collapse":"{}"}}"#,
                b64_encode(&sealed),
                hex_encode(&collapse)
            ),
        });
    }
    // Blobs a device must refuse, each next to the key it is tried with.
    let n = h32(NOTIFY_KEYS[1]);
    let kp = k_push(&n);
    let push_id = [0x11; 16];
    let nonce = [0x22; 12];
    let good = payload_inputs().remove(0).3;
    let sealed = seal_push_with_nonce(&kp, &nonce, &push_id, &good).unwrap();
    let raw_seal =
        |plain: &[u8]| crabitty_crypto::seal_with_nonce(&kp, &nonce, &push_aad(&push_id), plain);
    let mut tampered = sealed.clone();
    *tampered.last_mut().unwrap() ^= 1;
    let mut version = sealed.clone();
    version[0] = 2;
    let mut refused = vec![
        (
            "the tag does not authenticate",
            hex_encode(&kp),
            push_id,
            tampered,
        ),
        (
            "another push_id in the associated data",
            hex_encode(&kp),
            [0x12; 16],
            sealed.clone(),
        ),
        (
            "K_notify used as the AEAD key instead of K_push",
            hex_encode(&n),
            push_id,
            sealed.clone(),
        ),
        (
            "version byte other than 0x01",
            hex_encode(&kp),
            push_id,
            version,
        ),
        (
            "shorter than the framing",
            hex_encode(&kp),
            push_id,
            sealed[..28].to_vec(),
        ),
    ];
    refused.push((
        "plaintext version 2",
        hex_encode(&kp),
        push_id,
        raw_seal(br#"{"v":2,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":"","at":1}"#),
    ));
    refused.push((
        "title over 80 bytes",
        hex_encode(&kp),
        push_id,
        raw_seal(format!(r#"{{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":"{}","at":1}}"#, "t".repeat(81)).as_bytes()),
    ));
    refused.push((
        "event id not a ULID",
        hex_encode(&kp),
        push_id,
        raw_seal(br#"{"v":1,"id":"not-a-ulid","kind":"bell","session":"","title":"","at":1}"#),
    ));
    refused.push((
        "plaintext over 512 bytes",
        hex_encode(&kp),
        push_id,
        raw_seal(format!(r#"{{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":"","at":1,"pad":"{}"}}"#, "p".repeat(450)).as_bytes()),
    ));
    PushVectors {
        format: format!("{} push vectors v1", crabitty_brand::PROTOCOL_CONTEXT),
        generator: GENERATOR.into(),
        warning: WARNING.into(),
        contexts: PushContexts {
            push_key: String::from_utf8(context::ctx(context::kdf::PUSH_KEY)).unwrap(),
            push_collapse: String::from_utf8(context::ctx(context::kdf::PUSH_COLLAPSE)).unwrap(),
            push_aad: String::from_utf8(context::ctx(context::aad::PUSH)).unwrap(),
        },
        keys,
        collapse_ids,
        payloads,
        refused: refused
            .into_iter()
            .map(|(reason, k, id, s)| RefusedCase {
                reason: reason.into(),
                k_push: k,
                push_id: hex_encode(&id),
                sealed: b64_encode(&s),
            })
            .collect(),
    }
}

fn check_push(v: &PushVectors) {
    for k in &v.keys {
        let n = h32(&k.k_notify);
        assert_eq!(hex_encode(&k_push(&n)), k.k_push);
        assert_eq!(hex_encode(&k_collapse(&n)), k.k_collapse);
        assert_ne!(k.k_push, k.k_collapse);
    }
    for c in &v.collapse_ids {
        let got = collapse_id(&h32(&c.k_notify), &c.session_id);
        let want = hex_decode::<16>(&c.collapse_id).unwrap();
        assert!(
            crabitty_crypto::ct_eq(&got, &want),
            "collapse of {:?}",
            c.session_id
        );
    }
    for p in &v.payloads {
        let kp = h32(&p.k_push);
        assert_eq!(hex_encode(&k_push(&h32(&p.k_notify))), p.k_push);
        let push_id = hex_decode::<16>(&p.push_id).unwrap();
        assert_eq!(hex_encode(&push_aad(&push_id)), p.aad);
        let sealed = b64_decode(&p.sealed).unwrap();
        assert_eq!(&sealed[1..13], unhex(&p.nonce).as_slice());
        let opened = open_push(&[kp], &push_id, &sealed).expect("payload opens");
        assert_eq!(
            (
                &*opened.id,
                &*opened.kind,
                &*opened.session,
                &*opened.title,
                opened.at_ms
            ),
            (
                &*p.payload.id,
                &*p.payload.kind,
                &*p.payload.session,
                &*p.payload.title,
                p.payload.at_ms
            )
        );
        assert_eq!(
            String::from_utf8(opened.to_json().unwrap().to_vec()).unwrap(),
            p.plaintext
        );
        assert!(p.plaintext.len() <= 512 && sealed.len() <= 640);
        assert!(p.plaintext.starts_with(r#"{"v":1,"id":""#));
    }
    for r in &v.refused {
        let sealed = b64_decode(&r.sealed).unwrap();
        let id = hex_decode::<16>(&r.push_id).unwrap();
        assert_eq!(
            open_push(&[h32(&r.k_push)], &id, &sealed),
            None,
            "{}",
            r.reason
        );
    }
}

#[test]
fn push_vectors_match_and_hold() {
    let text = std::fs::read_to_string(fixture("push_vectors.json")).unwrap();
    let v: PushVectors = serde_json::from_str(&text).unwrap();
    check_push(&v);
    assert_eq!(
        v,
        push_vectors(),
        "fixtures/push_vectors.json is out of date"
    );
}

// ------------------------------------------------------------------ hosted samples

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hosted {
    format: String,
    generator: String,
    warning: String,
    grant_key: GrantKey,
    headers: HeaderNames,
    keys: Vec<Key>,
    grants: Vec<GrantCase>,
    enrolments: Vec<Enrolment>,
    signed_requests: Vec<Request>,
    answers: Vec<Answer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantKey {
    seed_hex: String,
    public: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderNames {
    signed: [String; 4],
    grant: String,
    public_key: String,
    authorization_scheme: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    private_hex: String,
    point: String,
    key_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantCase {
    svc: String,
    sub: String,
    iat: u64,
    exp: u64,
    token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrolment {
    grant: String,
    point: String,
    proof_hex: String,
    pop: String,
    headers: BTreeMap<String, String>,
    body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    name: String,
    role: String,
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: String,
    signed_bytes_hex: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    endpoint: String,
    status: u16,
    body: String,
    accepted: bool,
    meaning: String,
}

/// The Phase 5 throw-away scalars (the same as `relay_samples.json`).
const KEYS: [(&str, &str); 2] = [
    (
        "0000000000000000000000000000000000000000000000000000000000000001",
        "BGsX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU",
    ),
    (
        "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
        "BGD-1LolWp0xyWHrdMY1bWjASbiSO2H6bOZpYi5g8p-2eQP-EAi4vJmkGunpVii8ZPLxsgwtfp9Rd6PClNRGIpk",
    ),
];
/// The throw-away Ed25519 seed of the fixture grant key.
const GRANT_SEED: [u8; 32] = [0x5e; 32];
const IAT: u64 = 1_800_000_000;

fn pkcs8(d: &[u8; 32], point: &[u8; 65]) -> Vec<u8> {
    let mut der = vec![0x30, 0x81, 0x87, 0x02, 0x01, 0x00];
    der.extend_from_slice(&[
        0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
        0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
    ]);
    der.extend_from_slice(&[0x04, 0x6d, 0x30, 0x6b, 0x02, 0x01, 0x01, 0x04, 0x20]);
    der.extend_from_slice(d);
    der.extend_from_slice(&[0xa1, 0x44, 0x03, 0x42, 0x00]);
    der.extend_from_slice(point);
    der
}

fn identity(scalar_hex: &str, point_b64: &str) -> Identity {
    let d = h32(scalar_hex);
    let point: [u8; 65] = b64_decode_len(point_b64, 65).unwrap().try_into().unwrap();
    let id = Identity::from_pkcs8(&pkcs8(&d, &point)).expect("test key imports");
    assert_eq!(id.public().sec1(), point);
    id
}

/// Records the one request a call makes and answers it.
struct Record {
    req: std::sync::Mutex<Option<crabitty_relay_client::HttpRequest>>,
    status: u16,
    body: &'static str,
}

impl crabitty_relay_client::Exchange for Record {
    fn exchange(
        &self,
        r: crabitty_relay_client::HttpRequest,
    ) -> Result<crabitty_relay_client::HttpResponse, crabitty_relay_client::ExchangeError> {
        *self.req.lock().unwrap() = Some(r);
        Ok(crabitty_relay_client::HttpResponse {
            status: self.status,
            headers: vec![],
            body: self.body.as_bytes().to_vec(),
        })
    }
}

fn record(status: u16, body: &'static str) -> Record {
    Record {
        req: std::sync::Mutex::new(None),
        status,
        body,
    }
}

fn to_request(name: &str, role: &str, r: crabitty_relay_client::HttpRequest) -> Request {
    let names = header_names();
    let seq = r.header(&names[1]).unwrap().parse().unwrap();
    let time = r.header(&names[2]).unwrap().parse().unwrap();
    Request {
        name: name.into(),
        role: role.into(),
        method: r.method.clone(),
        target: r.target().into(),
        signed_bytes_hex: hex_encode(&signed_bytes(&r.method, r.target(), seq, time, &r.body)),
        headers: r.headers.iter().cloned().collect(),
        body: String::from_utf8(r.body).unwrap(),
    }
}

const PUSH_ID: &str = "0123456789abcdef0123456789abcdef";

fn hosted() -> Hosted {
    let ids: Vec<Identity> = KEYS.iter().map(|(d, p)| identity(d, p)).collect();
    let (daemon, device) = (&ids[0], &ids[1]);
    let gk = TestGrantKey::from_seed(&GRANT_SEED);
    let mint = |svc: Service, id: &Identity, exp: u64| {
        let c = Claims {
            svc,
            sub: id.key_id(),
            acct: [0; 16],
            iat: IAT,
            exp,
            lim: BTreeMap::new(),
        };
        GrantCase {
            svc: svc.as_str().into(),
            sub: id.key_id().hex(),
            iat: IAT,
            exp,
            token: gk.sign(&c),
        }
    };
    let grants = vec![
        mint(Service::Relay, daemon, IAT + 7 * 86_400),
        mint(Service::Relay, device, IAT + 86_400),
        mint(Service::Sync, daemon, IAT + 3_600),
    ];
    let mut enrolments = Vec::new();
    for g in &grants[..1] {
        let ex = record(
            201,
            r#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":10,"relay_time":1800000000000}"#,
        );
        let u = RelayUrl::parse("https://relay.example").unwrap();
        crabitty_relay_client::enroll_with_grant(
            &ex,
            &u,
            daemon,
            &g.token,
            crabitty_relay_client::Intervals::default(),
        )
        .unwrap();
        let r = ex.req.lock().unwrap().take().unwrap();
        let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        let point = daemon.public().sec1();
        enrolments.push(Enrolment {
            grant: g.token.clone(),
            point: b64_encode(&point),
            proof_hex: hex_encode(&enroll_proof_bytes(&g.token, &point)),
            pop: body["pop"].as_str().unwrap().into(),
            headers: r.headers.iter().cloned().collect(),
            body: String::from_utf8(r.body).unwrap(),
        });
    }
    let u = RelayUrl::parse("https://relay.example").unwrap();
    let seqs = Sequencer::in_memory();
    let clock = ManualClock::new(1_800_000_000_000);
    let by_daemon = SignedBy {
        relay: &u,
        key: daemon,
        seqs: &seqs,
        clock: &clock,
    };
    let by_device = SignedBy {
        key: device,
        ..by_daemon
    };
    let push_id = hex_decode::<16>(PUSH_ID).unwrap();
    let mut signed_requests = Vec::new();

    let ex = record(204, "");
    crabitty_relay_client::renew_grant(&ex, &by_daemon, &grants[0].token).unwrap();
    signed_requests.push(to_request(
        "renew",
        "daemon",
        ex.req.lock().unwrap().take().unwrap(),
    ));

    let ex = record(201, r#"{"push_id":"0123456789abcdef0123456789abcdef"}"#);
    let tok = PushToken::parse("https://push.example/up/abc123").unwrap();
    crabitty_relay_client::register_push(
        &ex,
        &by_device,
        Some(&grants[1].token),
        PushProvider::UnifiedPush,
        &tok,
    )
    .unwrap();
    signed_requests.push(to_request(
        "push register",
        "device",
        ex.req.lock().unwrap().take().unwrap(),
    ));

    let ex = record(201, r#"{"push_id":"0123456789abcdef0123456789abcdef"}"#);
    let tok = PushToken::parse(&format!("fake:{}", device.key_id().hex())).unwrap();
    crabitty_relay_client::register_push(&ex, &by_device, None, PushProvider::Fake, &tok).unwrap();
    signed_requests.push(to_request(
        "push register (none authorizer)",
        "device",
        ex.req.lock().unwrap().take().unwrap(),
    ));

    let ex = record(204, "");
    crabitty_relay_client::delete_push(&ex, &by_device, Some(&grants[1].token), &push_id).unwrap();
    signed_requests.push(to_request(
        "push delete",
        "device",
        ex.req.lock().unwrap().take().unwrap(),
    ));

    let pv = push_vectors();
    let sealed = b64_decode(&pv.payloads[0].sealed).unwrap();
    let collapse = hex_decode::<16>(&pv.collapse_ids[1].collapse_id).unwrap();
    let ex = record(202, "");
    crabitty_relay_client::send_push(&ex, &by_daemon, &push_id, &sealed, Some(&collapse)).unwrap();
    signed_requests.push(to_request(
        "push send",
        "daemon",
        ex.req.lock().unwrap().take().unwrap(),
    ));
    let ex = record(202, "");
    crabitty_relay_client::send_push(&ex, &by_daemon, &push_id, &sealed, None).unwrap();
    signed_requests.push(to_request(
        "push send without collapse",
        "daemon",
        ex.req.lock().unwrap().take().unwrap(),
    ));

    let a = |endpoint: &str, status: u16, body: &str, accepted: bool, meaning: &str| Answer {
        endpoint: endpoint.into(),
        status,
        body: body.into(),
        accepted,
        meaning: meaning.into(),
    };
    let answers = vec![
        a(
            "POST /v1/enroll",
            201,
            r#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":10,"relay_time":1800000000000}"#,
            true,
            "enrolled (the Phase 5 answer)",
        ),
        a(
            "POST /v1/enroll",
            401,
            r#"{"error":"unauthorized"}"#,
            true,
            "a grant that does not verify, names another service or subject, or has expired",
        ),
        a(
            "POST /v1/enroll",
            402,
            r#"{"error":"not_entitled"}"#,
            true,
            "a deny-listed subject",
        ),
        a(
            "POST /v1/heartbeat",
            402,
            r#"{"error":"lapsed"}"#,
            true,
            "the relay grant expired without renewal",
        ),
        a("PUT /v1/daemon/grant", 204, "", true, "renewed"),
        a(
            "POST /v1/push",
            201,
            r#"{"push_id":"0123456789abcdef0123456789abcdef"}"#,
            true,
            "registered",
        ),
        a(
            "POST /v1/push",
            201,
            r#"{"push_id":"0123456789ABCDEF0123456789ABCDEF"}"#,
            false,
            "uppercase hex",
        ),
        a(
            "POST /v1/push",
            201,
            r#"{"push_id":"0123456789abcdef0123456789abcdef","token":"x"}"#,
            false,
            "unknown field",
        ),
        a(
            "POST /v1/push",
            400,
            r#"{"error":"bad_request"}"#,
            true,
            "provider not configured, or a token the address policy refuses",
        ),
        a("DELETE /v1/push/{push_id}", 204, "", true, "deleted"),
        a("POST /v1/push/{push_id}/send", 202, "", true, "accepted"),
        a(
            "POST /v1/push/{push_id}/send",
            410,
            r#"{"error":"gone"}"#,
            true,
            "the provider token is dead: drop the target",
        ),
        a(
            "POST /v1/push/{push_id}/send",
            429,
            r#"{"error":"limited"}"#,
            true,
            "rate or relay.pushes_day",
        ),
        a(
            "POST /v1/push/{push_id}/send",
            402,
            r#"{"error":"lapsed"}"#,
            true,
            "the sending daemon's grant expired",
        ),
        a(
            "GET /v1/inbox",
            200,
            r#"{"notices":[],"next":7,"service_ends":[{"handle":"0123456789abcdef0123456789abcdef","ends_ms":1800604800000}]}"#,
            false,
            "next must be after when no notice is returned (after=0 here)",
        ),
        a(
            "GET /v1/inbox",
            200,
            r#"{"notices":[],"next":0,"service_ends":[{"handle":"0123456789abcdef0123456789abcdef","ends_ms":1800604800000}]}"#,
            true,
            "a watch whose daemon's service ends",
        ),
        a(
            "GET /v1/inbox",
            200,
            r#"{"notices":[],"next":0}"#,
            true,
            "nothing ends (the field is optional)",
        ),
        a(
            "GET /v1/inbox",
            200,
            r#"{"notices":[],"next":0,"service_ends":null}"#,
            false,
            "null",
        ),
        a(
            "GET /v1/inbox",
            200,
            r#"{"notices":[],"next":0,"service_ends":[{"handle":"0123456789abcdef0123456789abcdef","ends_ms":1},{"handle":"0123456789abcdef0123456789abcdef","ends_ms":2}]}"#,
            false,
            "a handle twice",
        ),
    ];
    Hosted {
        format: format!(
            "{} relay hosted samples v1",
            crabitty_brand::PROTOCOL_CONTEXT
        ),
        generator: GENERATOR.into(),
        warning: WARNING.into(),
        grant_key: GrantKey {
            seed_hex: hex_encode(&GRANT_SEED),
            public: b64_encode(&gk.public()),
        },
        headers: HeaderNames {
            signed: header_names(),
            grant: grant_header_name(),
            public_key: public_key_header_name(),
            authorization_scheme: crabitty_relay_client::hosted::GRANT_SCHEME.into(),
        },
        keys: KEYS
            .iter()
            .zip(&ids)
            .map(|((d, p), id)| Key {
                private_hex: (*d).into(),
                point: (*p).into(),
                key_id: id.key_id().hex(),
            })
            .collect(),
        grants,
        enrolments,
        signed_requests,
        answers,
    }
}

/// Whether this client accepts an answer sample (its parser for the
/// endpoint, or the error code it classifies).
fn accepted(a: &Answer) -> bool {
    let b = a.body.as_bytes();
    match (a.endpoint.as_str(), a.status) {
        (_, 400..=599) => error_code(b) != ErrorCode::Unknown,
        ("POST /v1/enroll", 201) => parse_enroll(b).is_ok(),
        ("POST /v1/push", 201) => parse_push_registration(b).is_ok(),
        ("GET /v1/inbox", 200) => parse_inbox(b, 0).is_ok(),
        (_, 202 | 204) => b.is_empty(),
        _ => false,
    }
}

fn check_hosted(h: &Hosted) {
    assert_eq!(h.headers.signed, header_names());
    assert_eq!(h.headers.grant, grant_header_name());
    assert_eq!(h.headers.public_key, public_key_header_name());
    let gk = TestGrantKey::from_seed(&h32(&h.grant_key.seed_hex));
    assert_eq!(b64_encode(&gk.public()), h.grant_key.public);
    let mut keys: BTreeMap<String, PublicKey> = BTreeMap::new();
    for k in &h.keys {
        let id = identity(&k.private_hex, &k.point);
        assert_eq!(id.key_id().hex(), k.key_id);
        keys.insert(k.key_id.clone(), id.public());
    }
    for g in &h.grants {
        let parsed = crabitty_grant::Grant::parse(&g.token).unwrap();
        assert!(parsed.verify(&gk.public()));
        assert_eq!(
            (parsed.svc.as_str(), parsed.sub.hex(), parsed.exp_s),
            (&*g.svc, g.sub.clone(), g.exp)
        );
    }
    for e in &h.enrolments {
        let point: [u8; 65] = b64_decode_len(&e.point, 65).unwrap().try_into().unwrap();
        let proof = enroll_proof_bytes(&e.grant, &point);
        assert_eq!(hex_encode(&proof), e.proof_hex);
        let key = PublicKey::from_sec1(&point).unwrap();
        let pop: [u8; 64] = b64_decode_len(&e.pop, 64).unwrap().try_into().unwrap();
        assert!(verify(&key, &proof, &pop), "pop");
        assert!(!verify(
            &key,
            &enroll_proof_bytes("other.grant", &point),
            &pop
        ));
        assert_eq!(e.headers["Authorization"], format!("Grant {}", e.grant));
        let body: serde_json::Value = serde_json::from_str(&e.body).unwrap();
        assert_eq!(body["key"], e.point);
        assert_eq!(body["pop"], e.pop);
    }
    let names = header_names();
    for r in &h.signed_requests {
        let get = |n: &str| {
            r.headers
                .get(n)
                .unwrap_or_else(|| panic!("{}: {n}", r.name))
                .clone()
        };
        let key = &keys[&get(&names[0])];
        let seq = get(&names[1]).parse().unwrap();
        let time = get(&names[2]).parse().unwrap();
        let sig: [u8; 64] = b64_decode_len(&get(&names[3]), 64)
            .unwrap()
            .try_into()
            .unwrap();
        let msg = signed_bytes(&r.method, &r.target, seq, time, r.body.as_bytes());
        assert_eq!(hex_encode(&msg), r.signed_bytes_hex, "{}", r.name);
        assert!(verify(key, &msg, &sig), "{}: signature", r.name);
        if r.role == "device" {
            assert_eq!(
                get(&public_key_header_name()),
                b64_encode(&key.sec1()),
                "{}",
                r.name
            );
        }
    }
    for a in &h.answers {
        assert_eq!(
            accepted(a),
            a.accepted,
            "{} {} {}",
            a.endpoint,
            a.status,
            a.body
        );
    }
}

/// Strips the random parts (ECDSA signatures) so the rest compares.
fn without_signatures(mut h: Hosted) -> Hosted {
    let sig = header_names()[3].clone();
    for e in &mut h.enrolments {
        e.pop.clear();
        e.body.clear();
    }
    for r in &mut h.signed_requests {
        if let Some(v) = r.headers.get_mut(&sig) {
            v.clear();
        }
    }
    h
}

#[test]
fn hosted_samples_verify_and_hold_the_shared_inputs() {
    let text = std::fs::read_to_string(fixture("hosted_samples.json")).unwrap();
    let h: Hosted = serde_json::from_str(&text).unwrap();
    check_hosted(&h);
    assert_eq!(
        without_signatures(h),
        without_signatures(hosted()),
        "fixtures/hosted_samples.json is out of date (see the module comment)"
    );
}

#[test]
fn freshly_generated_samples_verify() {
    check_push(&push_vectors());
    check_hosted(&hosted());
}

/// Prints both fixture files.
#[test]
#[ignore = "generator for tests/fixtures/{push_vectors,hosted_samples}.json"]
fn print_fixtures() {
    println!("----- push_vectors.json");
    println!("{}", serde_json::to_string_pretty(&push_vectors()).unwrap());
    println!("----- hosted_samples.json");
    println!("{}", serde_json::to_string_pretty(&hosted()).unwrap());
    println!("----- end");
}
