//! The `relay_answers` fuzz seeds of the hosted additions
//! (supporter-services spec 23.4): each must still reach the code it was
//! written for (a payload that opens with the fuzz key, a page with
//! `service_ends`, the new error codes), so the fuzzer starts from
//! inputs that pass the parsers. Regenerate with
//! `cargo test -p <crate> --test push_seeds -- --ignored write_seeds`.

use std::path::{Path, PathBuf};

use hermitty_relay_client::answers::{ErrorCode, error_code, parse_inbox, parse_push_registration};
use hermitty_relay_client::encoding::b64_encode;
use hermitty_relay_client::fuzz::{FUZZ_KEY, FUZZ_NOW_MS, FUZZ_PUSH_ID};
use hermitty_relay_client::push::seal_push_with_nonce;
use hermitty_relay_client::{PushDelivery, PushPayload, PushReceiver, k_push};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/relay_answers")
}

fn payload() -> PushPayload {
    PushPayload::new(
        "01KAB3CDEFGHJKMNPQRSTVWXYZ",
        "command.finished",
        "build",
        "make finished",
        FUZZ_NOW_MS,
    )
    .unwrap()
}

/// `(file name, status selector byte, body)`.
fn seeds() -> Vec<(&'static str, u8, Vec<u8>)> {
    let sealed =
        seal_push_with_nonce(&k_push(&FUZZ_KEY), &[7; 12], &FUZZ_PUSH_ID, &payload()).unwrap();
    let notice = format!(
        r#"{{"v":1,"notice":"{}","handle":"01010101010101010101010101010101"}}"#,
        b64_encode(&[1; 45])
    );
    vec![
        (
            "push_registration",
            0x01,
            br#"{"push_id":"0123456789abcdef0123456789abcdef"}"#.to_vec(),
        ),
        (
            "inbox_service_ends",
            0x00,
            br#"{"notices":[],"next":0,"service_ends":[{"handle":"01010101010101010101010101010101","ends_ms":1800000000000}]}"#.to_vec(),
        ),
        ("push_payload_plain", 0x00, payload().to_json().unwrap().to_vec()),
        ("push_sealed", 0x00, sealed),
        ("push_notice_delivery", 0x00, notice.into_bytes()),
        ("lapsed", 0xf0, br#"{"error":"lapsed"}"#.to_vec()),
        ("gone", 0xf1, br#"{"error":"gone"}"#.to_vec()),
        ("push_accepted", 0xf2, Vec::new()),
        ("limited", 0xf3, br#"{"error":"limited"}"#.to_vec()),
    ]
}

#[test]
fn the_push_seeds_are_committed_and_reach_their_code() {
    for (name, sel, body) in seeds() {
        let got = std::fs::read(dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(got[0], sel, "{name}");
        // Sealed seeds carry a fixed nonce; the rest must match exactly.
        assert_eq!(&got[1..], &body[..], "{name} is out of date");
    }
    let body = |n: &str| std::fs::read(dir().join(n)).unwrap()[1..].to_vec();
    assert!(parse_push_registration(&body("push_registration")).is_ok());
    assert_eq!(
        parse_inbox(&body("inbox_service_ends"), 0)
            .unwrap()
            .service_ends
            .len(),
        1
    );
    assert_eq!(
        PushPayload::from_json(&body("push_payload_plain")).unwrap(),
        payload()
    );
    let mut rx = PushReceiver::new();
    rx.set_key(hermitty_crypto::KeyId([0x03; 16]), 1, &FUZZ_KEY)
        .unwrap();
    assert_eq!(
        rx.receive(&FUZZ_PUSH_ID, &body("push_sealed"), FUZZ_NOW_MS)
            .unwrap()
            .payload,
        payload()
    );
    assert!(matches!(
        PushDelivery::parse(&body("push_notice_delivery")),
        Some(PushDelivery::Notice { .. })
    ));
    assert_eq!(error_code(&body("lapsed")), ErrorCode::Lapsed);
    assert_eq!(error_code(&body("gone")), ErrorCode::Gone);
}

#[test]
#[ignore = "writes fuzz/seeds/relay_answers/ (the push seeds)"]
fn write_seeds() {
    for (name, sel, body) in seeds() {
        let mut b = vec![sel];
        b.extend_from_slice(&body);
        std::fs::write(dir().join(name), b).unwrap();
    }
}
