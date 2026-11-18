//! Sealing vectors (spec 11.1, 23.1): blob ids, blob keys, associated data
//! and sealed blobs for fixed keys and nonces, in
//! `tests/fixtures/sealing.json`. Each vector is checked twice: through
//! the crate (`blob_id`, `seal_blob_with_nonce`, `open_blob`) and from the
//! spec's formulas written out here with the crypto crate's primitives, so
//! the format, not only the round trip, is pinned.
//!
//! The sealed bytes depend on ruzstd's compressor output; a ruzstd upgrade
//! that changes it changes `sealed` (regenerate with this crate's
//! `cargo test --test sealing -- --ignored`, after checking that the
//! opening checks still pass on the old fixtures).

use std::path::PathBuf;

use hermitty_crypto::{context, hkdf_sha256, hmac_sha256};
use hermitty_relay_client::encoding::hex_encode;
use hermitty_sync::{SyncKey, blob_id, open_blob, seal_blob_with_nonce};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    k_sync: String,
    epoch: u32,
    ns: String,
    logical: String,
    version: u64,
    nonce: String,
    plaintext: String,
    blob_id: String,
    blob_key: String,
    aad: String,
    sealed: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    description: String,
    cases: Vec<Case>,
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sealing.json")
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s).try_into().unwrap()
}

/// The spec's formulas, written out (11.1).
fn spec_id(k: &[u8; 32], logical: &str) -> [u8; 16] {
    let mut m = context::ctx("sync name v1");
    m.push(0);
    m.extend_from_slice(logical.as_bytes());
    hmac_sha256(k, &m)[..16].try_into().unwrap()
}

fn spec_key(k: &[u8; 32], id: &[u8; 16]) -> [u8; 32] {
    let mut info = context::ctx("sync blob v1");
    info.push(0);
    info.extend_from_slice(id);
    hkdf_sha256(k, &[], &info)
}

fn spec_aad(ns: &[u8; 16], id: &[u8; 16], version: u64, epoch: u32) -> Vec<u8> {
    let mut a = context::ctx("sync v1");
    a.push(0);
    a.extend_from_slice(ns);
    a.extend_from_slice(id);
    a.extend_from_slice(&version.to_be_bytes());
    a.extend_from_slice(&epoch.to_be_bytes());
    a
}

/// (name, `K_sync`, epoch, namespace, logical name, version, nonce,
/// plaintext).
type Input = (
    &'static str,
    [u8; 32],
    u32,
    [u8; 16],
    &'static str,
    u64,
    [u8; 12],
    Vec<u8>,
);

fn inputs() -> Vec<Input> {
    let mut seq = [0u8; 32];
    for (i, b) in seq.iter_mut().enumerate() {
        *b = i as u8;
    }
    vec![
        (
            "config",
            seq,
            1,
            [0x10; 16],
            "config",
            1,
            [0; 12],
            b"font.size = 13\n".to_vec(),
        ),
        (
            "theme",
            [0xa5; 32],
            7,
            [0x01; 16],
            "theme:dark.toml",
            42,
            [0xff; 12],
            b"[colors]\nbackground = \"#101010\"\nforeground = \"#e0e0e0\"\n".to_vec(),
        ),
        (
            "plugin",
            [0x3c; 32],
            u32::MAX,
            [0xfe; 16],
            "plugin:io.example.ssh/hosts.toml",
            (1 << 63) - 1,
            [7; 12],
            b"[[host]]\nname = \"db\"\n".repeat(20),
        ),
        (
            "empty",
            [0x01; 32],
            0,
            [0x77; 16],
            "theme:empty.toml",
            3,
            [9; 12],
            Vec::new(),
        ),
    ]
}

#[test]
#[ignore = "regenerates tests/fixtures/sealing.json"]
fn regenerate_sealing_vectors() {
    let mut cases = Vec::new();
    for (name, k, epoch, ns, logical, version, nonce, plain) in inputs() {
        let key = SyncKey::new(k, epoch, ns);
        let id = blob_id(&key, logical);
        let sealed = seal_blob_with_nonce(&key, &id, version, &plain, &nonce).unwrap();
        cases.push(Case {
            name: name.into(),
            k_sync: hex_encode(&k),
            epoch,
            ns: hex_encode(&ns),
            logical: logical.into(),
            version,
            nonce: hex_encode(&nonce),
            plaintext: hex_encode(&plain),
            blob_id: hex_encode(&id),
            blob_key: hex_encode(&spec_key(&k, &id)),
            aad: hex_encode(&spec_aad(&ns, &id, version, epoch)),
            sealed: hex_encode(&sealed),
        });
    }
    let f = File {
        description: "settings-sync blob vectors (spec 11.1): throw-away keys, fixed nonces (fixtures only: a nonce is never reused in use)".into(),
        cases,
    };
    let mut out = serde_json::to_string_pretty(&f).unwrap();
    out.push('\n');
    std::fs::write(path(), out).unwrap();
}

#[test]
fn sealing_vectors_hold() {
    let f: File = serde_json::from_slice(&std::fs::read(path()).unwrap()).unwrap();
    assert_eq!(f.cases.len(), inputs().len());
    for c in &f.cases {
        let k: [u8; 32] = arr(&c.k_sync);
        let ns: [u8; 16] = arr(&c.ns);
        let id: [u8; 16] = arr(&c.blob_id);
        let key = SyncKey::new(k, c.epoch, ns);
        let plain = unhex(&c.plaintext);
        let sealed = unhex(&c.sealed);
        // Names, keys and associated data: the crate and the formulas.
        assert_eq!(blob_id(&key, &c.logical), id, "{}", c.name);
        assert_eq!(spec_id(&k, &c.logical), id, "{}", c.name);
        assert_eq!(spec_key(&k, &id).to_vec(), unhex(&c.blob_key), "{}", c.name);
        assert_eq!(
            spec_aad(&ns, &id, c.version, c.epoch),
            unhex(&c.aad),
            "{}",
            c.name
        );
        // Framing: 0x01, the nonce, then the AEAD output of zstd(plaintext).
        assert_eq!(sealed[0], 0x01);
        assert_eq!(&sealed[1..13], &unhex(&c.nonce)[..]);
        let packed = hermitty_crypto::open(&arr(&c.blob_key), &unhex(&c.aad), &sealed)
            .expect("opens with the spec's key and AAD");
        let mut dec = ruzstd_decode(&packed);
        assert_eq!(std::mem::take(&mut dec), plain, "{}", c.name);
        // The crate opens it and seals it identically.
        assert_eq!(open_blob(&key, &id, c.version, &sealed).unwrap(), plain);
        let again = seal_blob_with_nonce(&key, &id, c.version, &plain, &arr(&c.nonce)).unwrap();
        assert_eq!(
            hex_encode(&again),
            c.sealed,
            "{}: ruzstd output changed?",
            c.name
        );
        // Any other version, epoch, namespace or id refuses it.
        if c.version > 1 {
            assert!(open_blob(&key, &id, c.version - 1, &sealed).is_err());
        }
        assert!(open_blob(&SyncKey::new(k, c.epoch ^ 1, ns), &id, c.version, &sealed).is_err());
        let mut ns2 = ns;
        ns2[0] ^= 1;
        assert!(open_blob(&SyncKey::new(k, c.epoch, ns2), &id, c.version, &sealed).is_err());
        let mut id2 = id;
        id2[15] ^= 1;
        assert!(open_blob(&key, &id2, c.version, &sealed).is_err());
    }
}

/// zstd decoding with ruzstd directly (not through the crate).
fn ruzstd_decode(b: &[u8]) -> Vec<u8> {
    use std::io::Read as _;
    let mut src = b;
    let mut d = ruzstd::decoding::StreamingDecoder::new(&mut src).unwrap();
    let mut out = Vec::new();
    d.read_to_end(&mut out).unwrap();
    out
}
