//! Fuzz target bodies (spec 23.4: `grant_token`, `service_url`), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay test
//! over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never panic
//! on any input; the assertions are the properties the parsers promise.

use crabitty_crypto::KeyId;

use crate::{Grant, Service, ServiceUrl};

/// The throw-away key the committed seeds' valid grants are signed with
/// (the seed of `tests/fixtures/grants.json`; a test key, never used
/// anywhere else).
pub const FUZZ_GRANT_SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];

/// The subjects the answer parser is asked about.
const FUZZ_SUBS: [KeyId; 2] = [KeyId([0x11; 16]), KeyId([0x22; 16])];

/// Grant tokens: the input as a token (parse, then the signature check
/// under the seeds' key), and as a `POST /v1/grant` answer body for two
/// subjects and every service. A token that parses keeps its text, and its
/// lifetime bound holds.
pub fn grant_token(data: &[u8]) {
    if let Ok(s) = std::str::from_utf8(data)
        && let Ok(g) = Grant::parse(s)
    {
        assert_eq!(g.raw(), s);
        assert!(s.len() <= crate::format::MAX_GRANT);
        let key = crate::testing::TestGrantKey::from_seed(&FUZZ_GRANT_SEED).public();
        let _ = g.verify(&key);
        let (_, p) = crate::format::parse_full(s).unwrap_or_else(|_| unreachable!());
        assert!(p.iat <= p.exp && p.exp - p.iat <= crate::format::MAX_LIFETIME_S);
    }
    for svc in Service::ALL {
        let Ok(url) = ServiceUrl::parse("https://TESTKEY-fuzz@grants.example", svc) else {
            continue;
        };
        if let Ok(out) = crate::client::parse_grant_answer(data, &FUZZ_SUBS, &url) {
            assert_eq!(out.len(), FUZZ_SUBS.len());
            for o in &out {
                if let crate::GrantOutcome::Refused { reason, .. } = o {
                    assert!(!reason.contains("TESTKEY-fuzz"));
                    assert!(reason.len() <= crate::client::MAX_REASON);
                }
            }
        }
    }
    let _ = crate::client::error_code(data);
}

/// Service URLs: every parse variant; an accepted URL never shows its
/// credential in `Display`, `Debug` or the redacted form, its base parses
/// back to itself without the credential, and its origin prefixes its
/// base.
pub fn service_url(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    for kind in Service::ALL {
        for allow in [false, true] {
            let Ok(u) = ServiceUrl::parse_with(s, kind, allow) else {
                continue;
            };
            let base = u.base();
            let bare = u.with_credential(None).unwrap_or_else(|| unreachable!());
            assert_eq!(ServiceUrl::parse_with(&base, kind, allow).ok(), Some(bare));
            assert!(base.starts_with(&u.origin()));
            let shown = u.redacted();
            assert_eq!(format!("{u}"), shown);
            assert_eq!(format!("{u:?}"), format!("ServiceUrl({shown:?})"));
            match u.credential() {
                Some(c) => {
                    let scheme_end = base.find("://").map_or(0, |i| i + 3);
                    let mut want = base.clone();
                    want.insert_str(scheme_end, "\u{2022}\u{2022}\u{2022}\u{2022}@");
                    assert_eq!(shown, want);
                    assert!(c.len() <= 128 && !base.contains('@'));
                }
                None => assert_eq!(shown, base),
            }
        }
    }
}
