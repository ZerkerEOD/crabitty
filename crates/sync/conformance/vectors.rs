//! The vector runner: the format `v: 1` of the services'
//! `internal/sync/WIRE.md` ("Conformance vector format"), read strictly
//! (unknown fields refused, as the Go runner does) and replayed against a
//! [`Target`] exactly as the Go runner replays it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hermitty_crypto::{Identity, KeySigner};
use hermitty_grant::Service;
use hermitty_grant::testing::{Claims, TestGrantKey};
use hermitty_relay_client::encoding::{b64_encode, hex_decode};
use hermitty_relay_client::{
    Clock, Exchange, HttpRequest, ManualClock, header_names, signed_bytes,
};
use hermitty_sync::header_name;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vector {
    pub v: u32,
    pub name: String,
    #[allow(dead_code)]
    pub description: String,
    pub authorizer: String,
    pub keys: BTreeMap<String, String>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    key: Option<String>,
    #[serde(default)]
    grant: String,
    #[serde(default)]
    advance_ms: i64,
    method: String,
    target: String,
    #[serde(default)]
    if_version: Option<Value>,
    #[serde(default)]
    body_hex: String,
    #[serde(default)]
    body_sealed_len: usize,
    #[serde(default)]
    content_type: String,
    #[serde(default)]
    sign_body_hex: Option<String>,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    time_offset_ms: i64,
    #[serde(default)]
    drop_headers: Vec<String>,
    #[serde(default)]
    set_headers: BTreeMap<String, String>,
    #[serde(default)]
    public_key_of: String,
    expect: Expect,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    status: u16,
    #[serde(default)]
    error: String,
    #[serde(default)]
    json: Option<Value>,
    #[serde(default)]
    body_hex: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

/// A server under test, fresh for one vector.
pub struct Target {
    pub exchange: Arc<dyn Exchange>,
    /// `scheme://host[:port]`.
    pub base: String,
    pub clock: Arc<dyn Clock>,
    /// Set when the server runs on a clock the test moves.
    pub manual: Option<Arc<ManualClock>>,
    /// The grant key the server verifies with (`static`/`remote`).
    pub grant_key: Option<TestGrantKey>,
}

pub fn load_dir(dir: &Path) -> Vec<(PathBuf, Vector)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no vectors in {}", dir.display());
    files
        .into_iter()
        .map(|p| {
            let v: Vector = serde_json::from_slice(&std::fs::read(&p).unwrap())
                .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            assert_eq!(v.v, 1, "{}: vector format", p.display());
            assert!(
                matches!(v.authorizer.as_str(), "none" | "static" | "remote"),
                "{}: authorizer",
                p.display()
            );
            (p, v)
        })
        .collect()
}

/// A P-256 identity from a raw private scalar (PKCS#8 v1 without the
/// public key; aws-lc computes it).
pub fn identity_of_scalar(hex: &str) -> Identity {
    let d = hex_decode::<32>(hex).expect("a 32-byte scalar in lowercase hex");
    let mut der = vec![
        0x30, 0x41, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
        0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x27, 0x30, 0x25,
        0x02, 0x01, 0x01, 0x04, 0x20,
    ];
    der.extend_from_slice(&d);
    Identity::from_pkcs8(&der).expect("a P-256 scalar")
}

/// A sync grant for `sub` under account `acct`, valid for an hour around
/// `now_ms`, signed by `key` (or by a throw-away key when the server
/// ignores grants).
pub fn mint_grant(
    key: Option<&TestGrantKey>,
    sub: hermitty_crypto::KeyId,
    acct: [u8; 16],
    now_ms: u64,
) -> String {
    let now = now_ms / 1000;
    let c = Claims {
        svc: Service::Sync,
        sub,
        acct,
        iat: now.saturating_sub(10),
        exp: now + 3600,
        lim: BTreeMap::new(),
    };
    match key {
        Some(k) => k.sign(&c),
        None => TestGrantKey::from_seed(&[0x42; 32]).sign(&c),
    }
}

/// Replays one vector; returns the number of steps skipped (clock
/// advances on a server whose clock the test cannot move).
pub fn run(v: &Vector, t: &Target) -> Result<usize, String> {
    let mut devs: BTreeMap<&str, (Identity, u64)> = BTreeMap::new();
    for (name, d) in &v.keys {
        devs.insert(name, (identity_of_scalar(d), 0));
    }
    let prefix = hermitty_brand::PROTOCOL_HEADER_PREFIX;
    let mut skipped = 0;
    for (i, s) in v.steps.iter().enumerate() {
        let where_ = format!("{} step {i} ({} {})", v.name, s.method, s.target);
        if s.advance_ms != 0 {
            let ms =
                u64::try_from(s.advance_ms).map_err(|_| format!("{where_}: negative advance"))?;
            match &t.manual {
                Some(m) => m.advance(ms),
                None => {
                    skipped += 1;
                    continue;
                }
            }
        }
        let mut body = hex_decode_vec(&s.body_hex).ok_or(format!("{where_}: body_hex"))?;
        if s.body_sealed_len > 0 {
            body = vec![0; s.body_sealed_len];
            body[0] = 0x01;
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        if !body.is_empty() {
            let ct = if s.content_type.is_empty() {
                "application/octet-stream"
            } else {
                &s.content_type
            };
            headers.push(("Content-Type".into(), ct.into()));
        }
        if let Some(iv) = &s.if_version {
            let raw = match iv {
                Value::Number(n) => n
                    .as_u64()
                    .ok_or(format!("{where_}: if_version"))?
                    .to_string(),
                Value::String(r) => r.clone(),
                _ => return Err(format!("{where_}: if_version")),
            };
            headers.push((header_name("If-Version"), raw));
        }
        if let Some(k) = &s.key {
            let now = t.clock.wall_ms();
            let (id, last) = devs
                .get_mut(k.as_str())
                .ok_or(format!("{where_}: unknown key {k}"))?;
            let seq = s.seq.unwrap_or(*last + 1);
            *last = (*last).max(seq);
            let signed = match &s.sign_body_hex {
                Some(h) => hex_decode_vec(h).ok_or(format!("{where_}: sign_body_hex"))?,
                None => body.clone(),
            };
            let tm = now
                .checked_add_signed(s.time_offset_ms)
                .ok_or(format!("{where_}: time"))?;
            let sig = id
                .try_sign(&signed_bytes(&s.method, &s.target, seq, tm, &signed))
                .map_err(|_| format!("{where_}: signing"))?;
            let [hk, hs, ht, hg] = header_names();
            headers.push((hk, id.key_id().hex()));
            headers.push((hs, seq.to_string()));
            headers.push((ht, tm.to_string()));
            headers.push((hg, b64_encode(&sig)));
            headers.push((header_name("Public-Key"), b64_encode(&id.public().sec1())));
            if !s.grant.is_empty() {
                let acct = hex_decode::<16>(&s.grant).ok_or(format!("{where_}: grant acct"))?;
                headers.push((
                    header_name("Grant"),
                    mint_grant(t.grant_key.as_ref(), KeySigner::key_id(id), acct, now),
                ));
            }
        }
        if !s.public_key_of.is_empty() {
            let (other, _) = devs
                .get(s.public_key_of.as_str())
                .ok_or(format!("{where_}: unknown key"))?;
            let p = b64_encode(&other.public().sec1());
            let name = header_name("Public-Key");
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
            headers.push((name, p));
        }
        for suffix in &s.drop_headers {
            let name = format!("{prefix}-{suffix}");
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
        }
        for (suffix, val) in &s.set_headers {
            if suffix.contains([' ', ':']) {
                return Err(format!("{where_}: header suffix"));
            }
            let name = format!("{prefix}-{suffix}");
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
            headers.push((name, val.clone()));
        }
        let req = HttpRequest {
            method: s.method.clone(),
            url: format!("{}{}", t.base, s.target),
            headers,
            body,
        };
        let r = t
            .exchange
            .exchange(req)
            .map_err(|e| format!("{where_}: exchange: {e}"))?;
        let text = String::from_utf8_lossy(&r.body);
        if r.status != s.expect.status {
            return Err(format!(
                "{where_}: status {}, want {} (body {text:?})",
                r.status, s.expect.status
            ));
        }
        if !s.expect.error.is_empty() {
            let want = format!(r#"{{"error":"{}"}}"#, s.expect.error);
            if r.body != want.as_bytes() {
                return Err(format!("{where_}: body {text:?}, want {want:?}"));
            }
        }
        if let Some(want) = &s.expect.json {
            let got: Value = serde_json::from_slice(&r.body)
                .map_err(|_| format!("{where_}: answer is not JSON: {text:?}"))?;
            if &got != want {
                return Err(format!("{where_}: answer {got}, want {want}"));
            }
        }
        if let Some(h) = &s.expect.body_hex
            && hex_decode_vec(h).as_deref() != Some(&r.body[..])
        {
            return Err(format!("{where_}: body differs"));
        }
        for (suffix, val) in &s.expect.headers {
            let name = format!("{prefix}-{suffix}");
            let got = r
                .headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(&name))
                .map(|(_, v)| v.as_str());
            if got != Some(val.as_str()) {
                return Err(format!("{where_}: header {suffix} {got:?}, want {val:?}"));
            }
        }
    }
    Ok(skipped)
}

fn hex_decode_vec(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| hex_decode::<1>(s.get(i..i + 2)?).map(|b| b[0]))
        .collect()
}
