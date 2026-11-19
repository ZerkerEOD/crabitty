//! The webhook signature (remote-sessions spec 14.2) against fixed
//! vectors. HMAC-SHA256 itself against RFC 4231's test cases 1, 2 and 6;
//! the signature header against values computed independently with
//! Python's `hmac` and `hashlib` modules (CPython 3.14), as
//! `"sha256=" + hmac.new(key, str(ts).encode() + b"." + body,
//! hashlib.sha256).hexdigest()`. `WEBHOOK.md` repeats the first vector.

use crabitty_plugin_notify_channels::sign::{
    hmac_sha256, signature, signature_header, timestamp_header, verify,
};
use crabitty_plugin_notify_channels::text::hex;

#[test]
fn rfc_4231_vectors() {
    assert_eq!(
        hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // A key longer than the block is hashed first.
    assert_eq!(
        hex(&hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

/// (key, timestamp, body, header value).
const VECTORS: &[(&[u8], u64, &[u8], &str)] = &[
    (
        b"whsec_0123456789abcdef",
        1_763_388_187,
        br#"{"v":1,"id":"01JD3K7Q8W2N5X0V6B9C4M1R7T","type":"command.finished"}"#,
        "sha256=ef756baf008ce055158283b2b96426b3cb62c73652fa25bd4382409fe73df2d8",
    ),
    (
        b"kkkkkkkkkkkkkkkk",
        0,
        b"",
        "sha256=ebac77380a421376b9a6f1792d4339f5d34a256efbdcfd07f7a4f92fa274ab29",
    ),
    (
        "ключ-ключ-ключ-ключ".as_bytes(),
        4_102_444_800,
        "{\"t\":\"é\"}".as_bytes(),
        "sha256=0c82fd9c829e16ea85043028e42228e44011bdc8e2d0b67b418e4c4d82a6b294",
    ),
    (
        b"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        1_700_000_000,
        b"{}",
        "sha256=70cf6623771562c9c1e502d121ca3d5d544af86b936ed8b68a6a0f4ab3368ae2",
    ),
];

#[test]
fn signature_header_vectors() {
    for (key, ts, body, want) in VECTORS {
        assert_eq!(&signature(key, *ts, body), want, "ts {ts}");
        assert!(verify(key, &ts.to_string(), want, body, *ts, 300));
    }
}

#[test]
fn receivers_refuse_tampering_and_stale_timestamps() {
    let (key, ts, body, sig) = VECTORS[0];
    assert!(verify(key, &ts.to_string(), sig, body, ts + 300, 300));
    assert!(!verify(key, &ts.to_string(), sig, body, ts + 301, 300));
    assert!(!verify(key, &ts.to_string(), sig, body, ts - 301, 300));
    assert!(!verify(key, &(ts + 1).to_string(), sig, body, ts, 300));
    assert!(!verify(
        b"another key 0123",
        &ts.to_string(),
        sig,
        body,
        ts,
        300
    ));
    let mut tampered = body.to_vec();
    tampered[1] ^= 1;
    assert!(!verify(key, &ts.to_string(), sig, &tampered, ts, 300));
    assert!(!verify(key, &format!("+{ts}"), sig, body, ts, 300));
    assert!(!verify(
        key,
        &ts.to_string(),
        &sig.to_uppercase(),
        body,
        ts,
        300
    ));
}

#[test]
fn header_names_use_the_brand_prefix() {
    let p = crabitty_brand::PROTOCOL_HEADER_PREFIX;
    assert_eq!(timestamp_header(), format!("X-{p}-Timestamp"));
    assert_eq!(signature_header(), format!("X-{p}-Signature"));
}
