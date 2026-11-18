//! The pages' short code (`docs/specs/supporter-services.md` 7.6) equals
//! the pairing crate's encoder and decodes with its decoder; the page
//! models' checker accepts what the pairing crate makes. The GUI itself
//! links no pairing crate (3.5): this is a test-only dependency.

#![cfg(target_os = "linux")]

use hermitty_gui::models::pairing_ui::{short_code, short_code_ok};

#[test]
fn short_code_matches_the_pairing_crate() {
    let mut cases = vec![
        ([0u8; 4], [0u8; 16]),
        ([0xff; 4], [0xff; 16]),
        ([1, 2, 3, 4], *b"0123456789abcdef"),
    ];
    // A spread of further inputs (a fixed sequence, no randomness).
    let mut x: u32 = 0x9e37_79b9;
    for _ in 0..200 {
        let mut p = [0u8; 4];
        let mut s = [0u8; 16];
        for b in p.iter_mut().chain(s.iter_mut()) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        cases.push((p, s));
    }
    for (p, s) in cases {
        let ours = short_code(p, &s);
        assert_eq!(ours.expose(), hermitty_pairing::short_code_encode(p, &s));
        assert!(short_code_ok(ours.expose()));
        let (dp, ds) = hermitty_pairing::short_code_decode(ours.expose()).expect("decodes");
        assert_eq!((dp, ds), (p, s));
    }
}
