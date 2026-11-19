//! Vectors shared with the Go relay (mobile spec 20.1):
//! - `fixtures/webpush_vectors.json`, a copy of the services repository's
//!   `internal/push/webpush/testdata/webpush_vectors.json` (RFC 8291
//!   `aes128gcm` bodies as the relay's `webpush` provider builds them,
//!   among them the inputs of RFC 8291 Appendix A);
//! - the Phase 6 push vectors of the relay client
//!   (`crates/relay-client/tests/fixtures/push_vectors.json`), opened here
//!   through `push.json` and the key store as the phone opens them.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;

use crabitty_mobile_push::open::fuzz::MemoryStore;
use crabitty_mobile_push::open::state::{HostEntry, PushFile, RelayEntry};
use crabitty_mobile_push::open::{
    WEBPUSH_AUTH, WEBPUSH_PRIVATE, k_notify_name, push_service, relay_service, webpush,
};
use crabitty_mobile_push::{PushKeyStore, PushOpen};
use crabitty_relay_client::encoding::{b64_decode, b64_encode, hex_decode};
use serde_json::Value;

fn fixture(p: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(p);
    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
}

fn b64<const N: usize>(v: &Value) -> [u8; N] {
    b64_decode(v.as_str().unwrap()).unwrap().try_into().unwrap()
}

fn bytes(v: &Value) -> Vec<u8> {
    b64_decode(v.as_str().unwrap()).unwrap()
}

#[test]
fn web_push_vectors_decrypt_and_reencrypt() {
    let f = fixture("tests/fixtures/webpush_vectors.json");
    let vectors = f["vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 3);
    for v in vectors {
        let name = v["name"].as_str().unwrap();
        let ua_private: [u8; 32] = b64(&v["ua_private"]);
        let ua_public: [u8; 65] = b64(&v["ua_public"]);
        let auth: [u8; 16] = b64(&v["auth"]);
        let as_private: [u8; 32] = b64(&v["as_private"]);
        let as_public: [u8; 65] = b64(&v["as_public"]);
        let salt: [u8; 16] = b64(&v["salt"]);
        let body = bytes(&v["body"]);
        assert_eq!(webpush::public_of(&ua_private), Some(ua_public), "{name}");
        assert_eq!(webpush::public_of(&as_private), Some(as_public), "{name}");
        // The receiver's side.
        let plain = webpush::decrypt(&ua_private, &auth, &body).unwrap();
        assert_eq!(
            &*plain,
            v["plaintext"].as_str().unwrap().as_bytes(),
            "{name}"
        );
        // RFC 8291 intermediates: the content key and nonce.
        let (cek, nonce) = webpush::intermediates(&ua_private, &auth, &body).unwrap();
        assert_eq!(cek, b64::<16>(&v["cek"]), "{name} cek");
        assert_eq!(nonce, b64::<12>(&v["nonce"]), "{name} nonce");
        // The sender's side gives the same bytes as the Go relay.
        let again = webpush::encrypt_with(&as_private, &salt, &ua_public, &auth, &plain).unwrap();
        assert_eq!(again, body, "{name} body");
        assert_eq!(u32::from_be_bytes(body[16..20].try_into().unwrap()), 4096);
        // The token the phone registers (compact JSON, 8.4).
        let token: Value = serde_json::from_str(v["token"].as_str().unwrap()).unwrap();
        assert_eq!(token["p256dh"], v["ua_public"]);
        assert_eq!(token["auth"], v["auth"]);
        // The relay vectors carry base64url(payload): it decodes back.
        if let Some(p) = v.get("payload") {
            let field = String::from_utf8(plain.to_vec()).unwrap();
            assert_eq!(
                crabitty_mobile_push::decode_field(field),
                Some(bytes(p)),
                "{name} payload"
            );
        }
    }
}

#[test]
fn the_rfc_8291_appendix_a_vector_matches_the_rfc_text() {
    // RFC 8291 Appendix A, the final message as the RFC prints it.
    let f = fixture("tests/fixtures/webpush_vectors.json");
    let v = &f["vectors"][0];
    assert_eq!(v["name"], "rfc8291_appendix_a");
    let rfc_body = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";
    assert_eq!(v["body"], rfc_body);
}

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mpush-vec-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn phase_6_push_vectors_open_through_push_json() {
    let f = fixture("../relay-client/tests/fixtures/push_vectors.json");
    for (n, p) in f["payloads"].as_array().unwrap().iter().enumerate() {
        let host = format!("{n:032x}");
        let d = temp(&format!("p6-{n}"));
        let push_id = p["push_id"].as_str().unwrap();
        PushFile {
            relays: vec![RelayEntry {
                url: "https://relay.example".into(),
                push_id: push_id.into(),
                provider: "fake".into(),
                token_sha256: "0".repeat(64),
                told: vec![host.clone()],
                vapid: None,
                inbox_after: 0,
            }],
            hosts: vec![HostEntry {
                id: host.clone(),
                name: "vector host".into(),
                epoch: 1,
                push: true,
                relay: None,
                watch: None,
                failure: None,
            }],
            ..PushFile::default()
        }
        .save(&d)
        .unwrap();
        let store = Arc::new(MemoryStore::default());
        store.put(
            &relay_service(),
            &k_notify_name(&host, 1),
            p["k_notify"].as_str().unwrap(),
        );
        assert!(hex_decode::<32>(p["k_notify"].as_str().unwrap()).is_some());
        let pl = &p["payload"];
        let at = pl["at_ms"].as_u64().unwrap();
        let sealed = bytes(&p["sealed"]);
        let got = crabitty_mobile_push::open_push(
            d.to_string_lossy().into_owned(),
            Arc::clone(&store) as Arc<dyn PushKeyStore>,
            sealed.clone(),
            at,
        );
        match got {
            PushOpen::Notification { content } => {
                assert_eq!(content.event_id, pl["id"].as_str().unwrap());
                assert_eq!(content.kind, pl["kind"].as_str().unwrap());
                assert_eq!(content.title, pl["title"].as_str().unwrap());
                assert_eq!(content.at_ms, at);
                assert_eq!(content.host, host);
                let s = pl["session"].as_str().unwrap();
                assert_eq!(content.session.as_deref(), (!s.is_empty()).then_some(s));
            }
            // A vector dated at the end of time is still opened by key;
            // only the clock decides staleness.
            other => panic!("vector {n}: {other:?}"),
        }
        // The provider field form decodes to the same payload.
        assert_eq!(
            crabitty_mobile_push::decode_field(b64_encode(&sealed)),
            Some(sealed)
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn a_relay_vector_body_opens_end_to_end_when_its_keys_are_stored() {
    // `relay_sealed_push` carries a filler payload that no K_notify opens:
    // the Web Push layer opens and the inner payload is Unreadable, which
    // proves the record plaintext reached the push opener.
    let f = fixture("tests/fixtures/webpush_vectors.json");
    let v = &f["vectors"][1];
    let store = Arc::new(MemoryStore::default());
    let ua: [u8; 32] = b64(&v["ua_private"]);
    let auth: [u8; 16] = b64(&v["auth"]);
    store.put(
        &push_service(),
        WEBPUSH_PRIVATE,
        &crabitty_relay_client::encoding::hex_encode(&ua),
    );
    store.put(
        &push_service(),
        WEBPUSH_AUTH,
        &crabitty_relay_client::encoding::hex_encode(&auth),
    );
    let body = bytes(&v["body"]);
    assert_eq!(
        crabitty_mobile_push::open::webpush_payload(&*store, &body),
        Some(bytes(&v["payload"]))
    );
    let d = temp("relay-vec");
    PushFile::default().save(&d).unwrap();
    assert_eq!(
        crabitty_mobile_push::open_webpush(
            d.to_string_lossy().into_owned(),
            store as Arc<dyn PushKeyStore>,
            body,
            1
        ),
        PushOpen::Unreadable
    );
    let _ = std::fs::remove_dir_all(&d);
}
