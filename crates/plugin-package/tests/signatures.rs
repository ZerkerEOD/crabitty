//! Signature verification (plugins spec 14.5): valid, tampered archive,
//! tampered trusted comment, wrong key, replay onto another plugin or
//! version, legacy format, endorsed versus unendorsed keys, a stale
//! publisher list. Signatures are made here in minisign's format with
//! test-only keys.

use blake2::{Blake2b512, Digest};
use crabitty_plugin_api::{PluginId, TrustLevel};
use crabitty_plugin_package::signature::{
    PublisherList, Statement, VerifyError, verify_detached, verify_package,
};
use ed25519_dalek::{Signer, SigningKey};

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

struct Key {
    sk: SigningKey,
    id: [u8; 8],
}

impl Key {
    fn new(seed: u8) -> Self {
        Self {
            sk: SigningKey::from_bytes(&[seed; 32]),
            id: [seed; 8],
        }
    }

    fn public(&self) -> String {
        let mut b = b"Ed".to_vec();
        b.extend_from_slice(&self.id);
        b.extend_from_slice(self.sk.verifying_key().as_bytes());
        b64(&b)
    }

    fn sign(&self, data: &[u8], comment: &str) -> String {
        let hash = Blake2b512::digest(data);
        let sig = self.sk.sign(&hash).to_bytes();
        let mut line = b"ED".to_vec();
        line.extend_from_slice(&self.id);
        line.extend_from_slice(&sig);
        let mut global = sig.to_vec();
        global.extend_from_slice(comment.as_bytes());
        let gsig = self.sk.sign(&global).to_bytes();
        format!(
            "untrusted comment: test\n{}\ntrusted comment: {comment}\n{}\n",
            b64(&line),
            b64(&gsig)
        )
    }
}

fn id(s: &str) -> PluginId {
    PluginId::parse(s).unwrap()
}

fn statement(i: &str, v: &str) -> String {
    Statement {
        id: id(i),
        version: v.parse().unwrap(),
    }
    .to_comment()
}

#[test]
fn signed_and_endorsed() {
    let publisher = Key::new(1);
    let stranger = Key::new(2);
    let archive = b"package bytes".to_vec();
    let sig = publisher.sign(&archive, &statement("dev.example.x", "1.0.0"));
    let list = PublisherList {
        serial: 1,
        publisher: vec![crabitty_plugin_package::signature::Publisher {
            name: "Example".into(),
            key: publisher.public(),
            ids: vec!["dev.example.".into()],
            revoked: false,
        }],
    };
    let v = verify_package(
        &archive,
        &sig,
        &id("dev.example.x"),
        &"1.0.0".parse().unwrap(),
        &list,
        &[],
    )
    .unwrap();
    assert_eq!(v.trust, TrustLevel::Trusted);

    // The same key outside its endorsed ids is only Signed.
    let sig2 = publisher.sign(&archive, &statement("org.other.y", "1.0.0"));
    let v = verify_package(
        &archive,
        &sig2,
        &id("org.other.y"),
        &"1.0.0".parse().unwrap(),
        &list,
        &[],
    )
    .unwrap();
    assert_eq!(v.trust, TrustLevel::Signed);

    // A stranger's valid signature, key offered by the registry entry.
    let s3 = stranger.sign(&archive, &statement("dev.example.x", "1.0.0"));
    let pk = stranger.public();
    let v = verify_package(
        &archive,
        &s3,
        &id("dev.example.x"),
        &"1.0.0".parse().unwrap(),
        &list,
        &[&pk],
    )
    .unwrap();
    assert_eq!(v.trust, TrustLevel::Signed);

    // Revoked: drops to Signed.
    let mut revoked = list.clone();
    revoked.publisher[0].revoked = true;
    let v = verify_package(
        &archive,
        &sig,
        &id("dev.example.x"),
        &"1.0.0".parse().unwrap(),
        &revoked,
        &[&publisher.public()],
    )
    .unwrap();
    assert_eq!(v.trust, TrustLevel::Signed);
}

#[test]
fn tampering_and_replay() {
    let k = Key::new(3);
    let pk = k.public();
    let archive = b"package bytes".to_vec();
    let sig = k.sign(&archive, &statement("dev.example.x", "1.2.0"));
    let none = PublisherList::default();
    let ver = |s: &str| s.parse::<semver::Version>().unwrap();

    let mut tampered = archive.clone();
    tampered[0] ^= 1;
    assert_eq!(
        verify_package(
            &tampered,
            &sig,
            &id("dev.example.x"),
            &ver("1.2.0"),
            &none,
            &[&pk]
        ),
        Err(VerifyError::BadSignature)
    );
    // Trusted comment changed after signing (downgrade or id swap).
    let forged = sig.replace("version=1.2.0", "version=9.9.9");
    assert_eq!(
        verify_package(
            &archive,
            &forged,
            &id("dev.example.x"),
            &ver("9.9.9"),
            &none,
            &[&pk]
        ),
        Err(VerifyError::BadSignature)
    );
    // Valid signature replayed onto another plugin or an older version.
    assert_eq!(
        verify_package(
            &archive,
            &sig,
            &id("dev.example.y"),
            &ver("1.2.0"),
            &none,
            &[&pk]
        ),
        Err(VerifyError::Mismatch)
    );
    assert_eq!(
        verify_package(
            &archive,
            &sig,
            &id("dev.example.x"),
            &ver("1.1.0"),
            &none,
            &[&pk]
        ),
        Err(VerifyError::Mismatch)
    );
    // Wrong key.
    assert_eq!(
        verify_package(
            &archive,
            &sig,
            &id("dev.example.x"),
            &ver("1.2.0"),
            &none,
            &[&Key::new(4).public()]
        ),
        Err(VerifyError::BadSignature)
    );
    // A signature with a non-plugin trusted comment.
    let other = k.sign(&archive, "timestamp:1 file:x");
    assert_eq!(
        verify_package(
            &archive,
            &other,
            &id("dev.example.x"),
            &ver("1.2.0"),
            &none,
            &[&pk]
        ),
        Err(VerifyError::NoStatement)
    );
    // Legacy (non-pre-hashed) signatures are refused.
    let legacy = sig.replacen(&b64(b"ED")[..2], &b64(b"Ed")[..2], 1);
    assert!(verify_detached(&archive, &legacy, &[&pk]).is_err());
    // Garbage.
    assert_eq!(
        verify_detached(&archive, "x", &[&pk]),
        Err(VerifyError::Malformed)
    );
}

#[test]
fn publisher_list_rollback() {
    let root = Key::new(9);
    let text = b"serial = 5\n".to_vec();
    let sig = root.sign(&text, "publishers");
    let rk = root.public();
    assert_eq!(
        PublisherList::verify(&text, &sig, &[&rk], 5)
            .unwrap()
            .serial,
        5
    );
    assert_eq!(
        PublisherList::verify(&text, &sig, &[&rk], 6),
        Err(VerifyError::StaleList {
            seen: 6,
            offered: 5
        })
    );
    assert_eq!(
        PublisherList::verify(&text, &sig, &[], 0),
        Err(VerifyError::BadSignature)
    );
}
