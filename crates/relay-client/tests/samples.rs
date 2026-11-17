//! Cross-verification with the Go relay (spec 15.3 "Fixtures"; the
//! services repository's `docs/relay.md`, "Cross-verification samples").
//!
//! - `fixtures/relay_samples.json` is written by this crate in the Go
//!   side's format; Go's `TestClientSamples` recomputes every byte string
//!   and verifies every signature in it. Here it is checked the same way
//!   and must still hold exactly the inputs below.
//! - The Go side's own samples are checked here when the services
//!   checkout is found (next to this repository or under
//!   `<ENV_PREFIX>_SERVICES_REPO`); otherwise that test says so and skips.
//! - `fixtures/notices.json` pins sealed notices for a fixed key and
//!   nonce (deterministic), which the relay never opens.
//!
//! Regenerate both files (new random signatures) with
//! `cargo test -p <crate> --test samples -- --ignored --nocapture print_fixtures`
//! and copy the printed files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hermitty_crypto::{Identity, KeyId, PublicKey, verify};
use hermitty_relay_client::encoding::{b64_decode_len, b64_encode, hex_decode, hex_encode};
use hermitty_relay_client::{
    EnrollToken, Notice, NoticeHost, NoticeKind, NotifyKey, enroll_context, enroll_pop,
    enroll_proof_bytes, header_names, notice::seal_notice_with_nonce, notice_aad, notice_context,
    open_notice, request_context, signed_bytes, signed_headers,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Samples {
    format: String,
    generator: String,
    contexts: Contexts,
    headers: [String; 4],
    keys: Vec<Key>,
    signed_bytes: Vec<Bytes>,
    enroll_proofs: Vec<Proof>,
    notice_aads: Vec<Aad>,
    signed_requests: Vec<Request>,
    enroll_pops: Vec<Pop>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contexts {
    request: String,
    enroll: String,
    notice: String,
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
struct Bytes {
    method: String,
    target: String,
    seq: u64,
    time_ms: u64,
    body_hex: String,
    bytes_hex: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    token: String,
    point: String,
    bytes_hex: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Aad {
    handle: String,
    bytes_hex: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    method: String,
    target: String,
    body_hex: String,
    headers: BTreeMap<String, String>,
    signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pop {
    token: String,
    point: String,
    pop: String,
}

fn format_name() -> String {
    format!("{} relay samples v1", hermitty_brand::PROTOCOL_CONTEXT)
}

/// The same throw-away test scalars as the Go side (1, RFC 6979's P-256
/// key, and a large one), with their points.
const KEYS: [(&str, &str); 3] = [
    (
        "0000000000000000000000000000000000000000000000000000000000000001",
        "BGsX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU",
    ),
    (
        "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
        "BGD-1LolWp0xyWHrdMY1bWjASbiSO2H6bOZpYi5g8p-2eQP-EAi4vJmkGunpVii8ZPLxsgwtfp9Rd6PClNRGIpk",
    ),
    (
        "7fffffff800000007fffffffffffffffde737d56d38bcf4279dce5617e3192a8",
        "BCr6OGs_K9zbg_TYP4-jh017dNy0VL1kT91r89Hy2o22chhL4cqoVjRitTbxCFLWZa6KZP3x641MlGrViXlvcpw",
    ),
];

const INPUTS: [(&str, &str, u64, u64, &str); 9] = [
    ("POST", "/v1/heartbeat", 1, 1_800_000_000_000, ""),
    (
        "POST",
        "/v1/heartbeat",
        2,
        1_800_000_060_000,
        r#"{"interval_s":60,"deadline_s":180}"#,
    ),
    ("POST", "/v1/bye", 3, 0, ""),
    (
        "PUT",
        "/v1/watch/0123456789abcdef0123456789abcdef",
        4,
        1_800_000_000_001,
        r#"{"device":"BGsX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU","unreachable":"AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","recovered":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE"}"#,
    ),
    (
        "DELETE",
        "/v1/watch/0123456789abcdef0123456789abcdef",
        5,
        1_800_000_000_002,
        "",
    ),
    ("GET", "/v1/inbox?after=5&wait=25", 6, 1_800_000_000_003, ""),
    ("GET", "/v1/inbox", 7, 1_800_000_000_004, ""),
    (
        "DELETE",
        "/v1/inbox?through=18446744073709551615",
        8,
        1_800_000_000_005,
        "",
    ),
    ("GET", "/v1/status", u64::MAX, u64::MAX, ""),
];

const TOKENS: [&str; 3] = [
    "t",
    "enrol-token 2026 with spaces",
    "~!\"#$%&'()*+,-./0123456789:;<=>?@[\\]^_`{|}",
];

const HANDLES: [&str; 3] = [
    "00000000000000000000000000000000",
    "0123456789abcdef0123456789abcdef",
    "ffffffffffffffffffffffffffffffff",
];

/// PKCS#8 v1 DER of a P-256 private scalar with its public point
/// (RFC 5208 around RFC 5915's `ECPrivateKey`).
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
    assert_eq!(der.len(), 0x87 + 3);
    der
}

fn identity(scalar_hex: &str, point_b64: &str) -> Identity {
    let d = hex_decode::<32>(scalar_hex).unwrap();
    let point: [u8; 65] = b64_decode_len(point_b64, 65).unwrap().try_into().unwrap();
    let id = Identity::from_pkcs8(&pkcs8(&d, &point)).expect("test key imports");
    assert_eq!(id.public().sec1(), point, "aws-lc derives the same point");
    id
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex");
    s.as_bytes()
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}

fn point_of(b64: &str) -> [u8; 65] {
    b64_decode_len(b64, 65).unwrap().try_into().unwrap()
}

fn generate(generator: &str) -> Samples {
    let ids: Vec<Identity> = KEYS.iter().map(|(d, p)| identity(d, p)).collect();
    let keys = KEYS
        .iter()
        .zip(&ids)
        .map(|((d, p), id)| Key {
            private_hex: (*d).into(),
            point: (*p).into(),
            key_id: id.key_id().hex(),
        })
        .collect();
    let names = header_names();
    let mut s = Samples {
        format: format_name(),
        generator: generator.into(),
        contexts: Contexts {
            request: request_context(),
            enroll: enroll_context(),
            notice: notice_context(),
        },
        headers: names.clone(),
        keys,
        signed_bytes: vec![],
        enroll_proofs: vec![],
        notice_aads: vec![],
        signed_requests: vec![],
        enroll_pops: vec![],
    };
    for (i, (m, t, seq, time, body)) in INPUTS.iter().enumerate() {
        let b = signed_bytes(m, t, *seq, *time, body.as_bytes());
        s.signed_bytes.push(Bytes {
            method: (*m).into(),
            target: (*t).into(),
            seq: *seq,
            time_ms: *time,
            body_hex: hex_encode(body.as_bytes()),
            bytes_hex: hex_encode(&b),
        });
        let id = &ids[i % ids.len()];
        let h = signed_headers(id, m, t, body.as_bytes(), *seq, *time);
        let signature = h[3].1.clone();
        s.signed_requests.push(Request {
            method: (*m).into(),
            target: (*t).into(),
            body_hex: hex_encode(body.as_bytes()),
            headers: h.into_iter().collect(),
            signature,
        });
    }
    for (i, tok) in TOKENS.iter().enumerate() {
        let id = &ids[i % ids.len()];
        let point = id.public().sec1();
        s.enroll_proofs.push(Proof {
            token: (*tok).into(),
            point: b64_encode(&point),
            bytes_hex: hex_encode(&enroll_proof_bytes(tok, &point)),
        });
        let pop = enroll_pop(id, &EnrollToken::parse(tok).unwrap());
        s.enroll_pops.push(Pop {
            token: (*tok).into(),
            point: b64_encode(&point),
            pop: b64_encode(&pop),
        });
    }
    for h in HANDLES {
        s.notice_aads.push(Aad {
            handle: h.into(),
            bytes_hex: hex_encode(&notice_aad(&hex_decode::<16>(h).unwrap())),
        });
    }
    s
}

/// Recomputes every byte string and verifies every signature of a samples
/// file, whichever side wrote it.
fn check(s: &Samples) {
    assert_eq!(s.format, format_name());
    assert_eq!(
        (
            &*s.contexts.request,
            &*s.contexts.enroll,
            &*s.contexts.notice
        ),
        (&*request_context(), &*enroll_context(), &*notice_context())
    );
    let names = header_names();
    assert_eq!(s.headers, names);
    let mut keys: BTreeMap<String, PublicKey> = BTreeMap::new();
    for k in &s.keys {
        let id = identity(&k.private_hex, &k.point);
        assert_eq!(id.key_id().hex(), k.key_id, "key id of {}", k.point);
        assert_eq!(KeyId::of_sec1(&point_of(&k.point)).hex(), k.key_id);
        keys.insert(k.key_id.clone(), id.public());
    }
    for b in &s.signed_bytes {
        let got = signed_bytes(&b.method, &b.target, b.seq, b.time_ms, &unhex(&b.body_hex));
        assert_eq!(
            hex_encode(&got),
            b.bytes_hex,
            "signed bytes of {} {}",
            b.method,
            b.target
        );
    }
    for p in &s.enroll_proofs {
        let got = enroll_proof_bytes(&p.token, &point_of(&p.point));
        assert_eq!(
            hex_encode(&got),
            p.bytes_hex,
            "enrol proof of {:?}",
            p.token
        );
    }
    for a in &s.notice_aads {
        let got = notice_aad(&hex_decode::<16>(&a.handle).unwrap());
        assert_eq!(hex_encode(&got), a.bytes_hex, "aad of {}", a.handle);
    }
    for r in &s.signed_requests {
        // Header names are matched case-insensitively, as HTTP does.
        let get = |n: &str| {
            let v: Vec<&String> = r
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v)
                .collect();
            assert_eq!(v.len(), 1, "{} {}: header {n}", r.method, r.target);
            v[0].clone()
        };
        let key = keys.get(&get(&names[0])).expect("signed by a sample key");
        let seq: u64 = hermitty_relay_client::encoding::parse_decimal(&get(&names[1])).unwrap();
        let time: u64 = hermitty_relay_client::encoding::parse_decimal(&get(&names[2])).unwrap();
        let sig: [u8; 64] = b64_decode_len(&get(&names[3]), 64)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(get(&names[3]), r.signature);
        let msg = signed_bytes(&r.method, &r.target, seq, time, &unhex(&r.body_hex));
        assert!(
            verify(key, &msg, &sig),
            "{} {}: signature",
            r.method,
            r.target
        );
        let mut other = msg.clone();
        other.push(0);
        assert!(
            !verify(key, &other, &sig),
            "{} {}: verifies over other bytes",
            r.method,
            r.target
        );
    }
    for p in &s.enroll_pops {
        let point = point_of(&p.point);
        let key = PublicKey::from_sec1(&point).unwrap();
        let pop: [u8; 64] = b64_decode_len(&p.pop, 64).unwrap().try_into().unwrap();
        assert!(
            verify(&key, &enroll_proof_bytes(&p.token, &point), &pop),
            "pop for {:?}",
            p.token
        );
        assert!(!verify(&key, &enroll_proof_bytes("other", &point), &pop));
    }
}

fn read(path: &Path) -> Samples {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

const GENERATOR: &str = "relay-client crate (Rust, aws-lc-rs)";

/// Strips what is random (signatures) so the rest can be compared.
fn without_signatures(mut s: Samples) -> Samples {
    let sig = header_names()[3].clone();
    for r in &mut s.signed_requests {
        r.signature.clear();
        if let Some(v) = r.headers.get_mut(&sig) {
            v.clear();
        }
    }
    for p in &mut s.enroll_pops {
        p.pop.clear();
    }
    s
}

#[test]
fn our_samples_verify_and_hold_the_shared_inputs() {
    let s = read(&fixture("relay_samples.json"));
    check(&s);
    assert_eq!(
        without_signatures(s),
        without_signatures(generate(GENERATOR)),
        "fixtures/relay_samples.json is out of date (see the module comment)"
    );
}

#[test]
fn freshly_generated_samples_verify() {
    check(&generate(GENERATOR));
}

/// The services checkout's samples file, if found.
fn go_samples() -> Option<PathBuf> {
    let rel = Path::new("internal")
        .join("relay")
        .join("testdata")
        .join("relay_samples.json");
    let var = format!("{}_SERVICES_REPO", hermitty_brand::ENV_PREFIX);
    if let Some(repo) = std::env::var_os(&var) {
        return Some(PathBuf::from(repo).join(&rel));
    }
    let name = format!("{}-services", hermitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&name).join(&rel))
        .find(|p| p.is_file())
}

#[test]
fn go_samples_verify_when_present() {
    let Some(path) = go_samples().filter(|p| p.is_file()) else {
        eprintln!(
            "skipping: the Go relay's samples were not found next to this checkout \
             (set {}_SERVICES_REPO to the services repository to cross-verify)",
            hermitty_brand::ENV_PREFIX
        );
        return;
    };
    let s = read(&path);
    check(&s);
    // The Go file holds the same inputs.
    let mut ours = without_signatures(generate(GENERATOR));
    ours.generator.clone_from(&s.generator);
    assert_eq!(without_signatures(s), ours);
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoticeCase {
    key_hex: String,
    nonce_hex: String,
    handle: String,
    plaintext: String,
    sealed_hex: String,
}

fn notice_cases() -> Vec<(NotifyKey, [u8; 12], [u8; 16], Notice)> {
    let host = |label: &str, tags: &[&str]| NoticeHost {
        id: "3f9c0a1e5b7d2c48".into(),
        label: label.into(),
        tags: tags.iter().map(|t| (*t).to_string()).collect(),
    };
    vec![
        (
            NotifyKey::from_bytes([0; 32]),
            [0; 12],
            [0; 16],
            Notice {
                kind: NoticeKind::Unreachable,
                host: host("prod1", &["prod"]),
                prepared_at: 1_800_000_000_000,
            },
        ),
        (
            NotifyKey::from_bytes(core::array::from_fn(|i| i as u8)),
            core::array::from_fn(|i| 0xa0 + i as u8),
            hex_decode::<16>("0123456789abcdef0123456789abcdef").unwrap(),
            Notice {
                kind: NoticeKind::Recovered,
                host: host("build \"box\" ü", &[]),
                prepared_at: 0,
            },
        ),
    ]
}

fn notice_fixtures() -> Vec<NoticeCase> {
    notice_cases()
        .into_iter()
        .map(|(k, nonce, handle, n)| NoticeCase {
            key_hex: hex_encode(k.bytes()),
            nonce_hex: hex_encode(&nonce),
            handle: hex_encode(&handle),
            plaintext: String::from_utf8(n.to_json().unwrap().to_vec()).unwrap(),
            sealed_hex: hex_encode(&seal_notice_with_nonce(&k, &nonce, &handle, &n).unwrap()),
        })
        .collect()
}

#[test]
fn sealed_notice_fixtures_match_and_open() {
    let text = std::fs::read_to_string(fixture("notices.json")).unwrap();
    let cases: Vec<NoticeCase> = serde_json::from_str(&text).unwrap();
    assert_eq!(
        cases,
        notice_fixtures(),
        "fixtures/notices.json is out of date"
    );
    for ((k, _, handle, n), c) in notice_cases().into_iter().zip(&cases) {
        let sealed = unhex(&c.sealed_hex);
        assert_eq!(sealed[0], 1);
        assert_eq!(&sealed[1..13], unhex(&c.nonce_hex).as_slice());
        assert_eq!(open_notice(&k, &handle, &sealed), Some(n));
        // The plaintext layout of spec 15.3, field order included.
        assert!(
            c.plaintext.starts_with(r#"{"v":1,"kind":""#),
            "{}",
            c.plaintext
        );
    }
}

/// Prints both fixture files (new random signatures).
#[test]
#[ignore = "generator for tests/fixtures/{relay_samples,notices}.json"]
fn print_fixtures() {
    println!("----- relay_samples.json");
    println!(
        "{}",
        serde_json::to_string_pretty(&generate(GENERATOR)).unwrap()
    );
    println!("----- notices.json");
    println!(
        "{}",
        serde_json::to_string_pretty(&notice_fixtures()).unwrap()
    );
    println!("----- end");
}
