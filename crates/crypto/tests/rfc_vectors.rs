//! Published test vectors for the Phase 6 primitives
//! (`docs/specs/supporter-services.md` 27.3, WP-CRYPTO6): HMAC-SHA-256
//! from RFC 4231 section 4, HKDF-SHA-256 from RFC 5869 appendix A, and
//! Ed25519 from RFC 8032 section 7.1, typed from the RFCs and cross-checked
//! once with Python's `hmac`/`hashlib` and python-cryptography 50.0.2
//! (CRYPTO6 report). Negative cases follow each group.

use hermitty_crypto::{ct_eq, ed25519_verify, hkdf_sha256, hmac_sha256, hmac_verify};

fn unhex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    assert!(s.len().is_multiple_of(2), "odd hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s).try_into().expect("length")
}

// ------------------------------------------------------------- RFC 4231

/// RFC 4231 section 4.2 to 4.8, test cases 1 to 7 (HMAC-SHA-256 rows).
/// Test case 5's output is truncated to 128 bits in the RFC (4.6).
fn rfc4231() -> Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    vec![
        // 4.2 Test Case 1.
        (
            vec![0x0b; 20],
            b"Hi There".to_vec(),
            unhex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"),
        ),
        // 4.3 Test Case 2: a key shorter than the output.
        (
            b"Jefe".to_vec(),
            b"what do ya want for nothing?".to_vec(),
            unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"),
        ),
        // 4.4 Test Case 3.
        (
            vec![0xaa; 20],
            vec![0xdd; 50],
            unhex("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"),
        ),
        // 4.5 Test Case 4.
        (
            (0x01..=0x19).collect(),
            vec![0xcd; 50],
            unhex("82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"),
        ),
        // 4.6 Test Case 5: truncation to 128 bits.
        (
            vec![0x0c; 20],
            b"Test With Truncation".to_vec(),
            unhex("a3b6167473100ee06e0c796c2955552b"),
        ),
        // 4.7 Test Case 6: a key larger than the block (hashed first).
        (
            vec![0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First".to_vec(),
            unhex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"),
        ),
        // 4.8 Test Case 7: key and data larger than the block.
        (
            vec![0xaa; 131],
            b"This is a test using a larger than block-size key and a larger than \
              block-size data. The key needs to be hashed before being used by the \
              HMAC algorithm."
                .to_vec(),
            unhex("9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"),
        ),
    ]
}

#[test]
fn rfc4231_hmac_sha256() {
    for (i, (key, data, want)) in rfc4231().into_iter().enumerate() {
        let tag = hmac_sha256(&key, &data);
        assert_eq!(&tag[..want.len()], want.as_slice(), "test case {}", i + 1);
        assert!(hmac_verify(&key, &data, &tag), "test case {}", i + 1);
    }
}

#[test]
fn rfc4231_negatives() {
    for (i, (key, data, _)) in rfc4231().into_iter().enumerate() {
        let tag = hmac_sha256(&key, &data);
        // Wrong key: one bit of the key, a longer key, an empty key.
        let mut k2 = key.clone();
        k2[0] ^= 1;
        assert!(!hmac_verify(&k2, &data, &tag), "case {}: wrong key", i + 1);
        let mut longer = key.clone();
        longer.push(0);
        // A key shorter than the 64-byte block is zero-padded (RFC 2104),
        // so appending one zero byte gives the same MAC; keys of 64 bytes
        // or more are hashed and differ.
        assert_eq!(
            hmac_verify(&longer, &data, &tag),
            key.len() < 64,
            "case {}: key with a zero appended",
            i + 1
        );
        assert!(!hmac_verify(&[], &data, &tag), "case {}: empty key", i + 1);
        // Altered message: each of the first bytes, an appended byte, a
        // dropped byte.
        for j in 0..data.len().min(32) {
            let mut d = data.clone();
            d[j] ^= 0x80;
            assert!(!hmac_verify(&key, &d, &tag), "case {}: byte {j}", i + 1);
        }
        let mut d = data.clone();
        d.push(0);
        assert!(!hmac_verify(&key, &d, &tag));
        assert!(!hmac_verify(&key, &data[..data.len() - 1], &tag));
        // Altered tag: every bit.
        for j in 0..32 {
            for bit in [0x01, 0x80] {
                let mut t = tag;
                t[j] ^= bit;
                assert!(!hmac_verify(&key, &data, &t), "case {}: tag {j}", i + 1);
            }
        }
        // Truncated MAC: `hmac_verify` takes only a full 32-byte tag, so a
        // truncated one cannot be passed; padded back to 32 bytes it fails,
        // and a comparison of a prefix with the full tag fails too.
        let mut padded = [0; 32];
        padded[..16].copy_from_slice(&tag[..16]);
        assert!(!hmac_verify(&key, &data, &padded));
        assert!(!ct_eq(&tag[..16], &tag));
        assert!(!ct_eq(&tag, &tag[..31]));
        assert!(ct_eq(&tag, &hmac_sha256(&key, &data)));
    }
}

// ------------------------------------------------------------- RFC 5869

struct HkdfCase {
    ikm: Vec<u8>,
    salt: Vec<u8>,
    info: Vec<u8>,
    okm: Vec<u8>,
}

/// RFC 5869 appendix A.1 to A.3 (the SHA-256 cases). Our function returns
/// 32 bytes; HKDF-Expand's first block `T(1) = HMAC(PRK, info ‖ 0x01)`
/// does not depend on `L` (RFC 5869 2.3), so it equals the first 32 bytes
/// of each listed OKM.
fn rfc5869() -> Vec<HkdfCase> {
    vec![
        // A.1 Test Case 1: basic test case with SHA-256 (L = 42).
        HkdfCase {
            ikm: vec![0x0b; 22],
            salt: (0x00..=0x0c).collect(),
            info: (0xf0..=0xf9).collect(),
            okm: unhex(
                "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf
                 34007208d5b887185865",
            ),
        },
        // A.2 Test Case 2: longer inputs and outputs (80-byte IKM, salt,
        // info; L = 82).
        HkdfCase {
            ikm: (0x00..=0x4f).collect(),
            salt: (0x60..=0xaf).collect(),
            info: (0xb0..=0xff).collect(),
            okm: unhex(
                "b11e398dc80327a1c8e7f78c596a49344f012eda2d4efad8a050cc4c19afa97c
                 59045a99cac7827271cb41c65e590e09da3275600c2f09b8367793a9aca3db71
                 cc30c58179ec3e87c14c01d5c1f3434f1d87",
            ),
        },
        // A.3 Test Case 3: zero-length salt and info (L = 42).
        HkdfCase {
            ikm: vec![0x0b; 22],
            salt: Vec::new(),
            info: Vec::new(),
            okm: unhex(
                "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d
                 9d201395faa4b61a96c8",
            ),
        },
    ]
}

#[test]
fn rfc5869_hkdf_sha256() {
    for (i, c) in rfc5869().iter().enumerate() {
        assert_eq!(
            hkdf_sha256(&c.ikm, &c.salt, &c.info).as_slice(),
            &c.okm[..32],
            "test case {}",
            i + 1
        );
    }
}

/// The PRKs of A.1 to A.3, checked through aws-lc-rs's HKDF-Expand from a
/// given PRK (`Prk::new_less_safe`) with the full `L`: the vectors as
/// typed are internally consistent, and Extract is what we think it is.
#[test]
fn rfc5869_prk_and_full_length() {
    use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Prk};
    struct L(usize);
    impl KeyType for L {
        fn len(&self) -> usize {
            self.0
        }
    }
    let prks = [
        "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5",
        "06a6b88c5853361a06104c9ceb35b45cef760014904671014a193f40c15fc244",
        "19ef24a32c717b167f33a91d6f648bdf96596776afdb6377ac434c1c293ccb04",
    ];
    for (c, prk) in rfc5869().iter().zip(prks) {
        // HKDF-Extract(salt, IKM) = HMAC-Hash(salt, IKM), salt defaulting
        // to HashLen zeros (2.2).
        let salt = if c.salt.is_empty() {
            vec![0; 32]
        } else {
            c.salt.clone()
        };
        assert_eq!(hmac_sha256(&salt, &c.ikm).as_slice(), unhex(prk).as_slice());
        let prk = Prk::new_less_safe(HKDF_SHA256, &unhex(prk));
        let info = [c.info.as_slice()];
        let mut out = vec![0; c.okm.len()];
        prk.expand(&info, L(c.okm.len()))
            .unwrap()
            .fill(&mut out)
            .unwrap();
        assert_eq!(out, c.okm);
    }
}

#[test]
fn hkdf_negatives_and_empty_salt() {
    let c = &rfc5869()[0];
    let base = hkdf_sha256(&c.ikm, &c.salt, &c.info);
    let mut ikm = c.ikm.clone();
    ikm[0] ^= 1;
    assert_ne!(hkdf_sha256(&ikm, &c.salt, &c.info), base, "ikm");
    let mut salt = c.salt.clone();
    salt[0] ^= 1;
    assert_ne!(hkdf_sha256(&c.ikm, &salt, &c.info), base, "salt");
    let mut info = c.info.clone();
    info.push(0);
    assert_ne!(hkdf_sha256(&c.ikm, &c.salt, &info), base, "info");
    assert_ne!(
        hkdf_sha256(&c.ikm, &c.salt, &c.info[..9]),
        base,
        "shorter info"
    );
    // "Salt not provided" (empty) equals HashLen zeros (RFC 5869 2.2),
    // the spec's "salt: none" (10.3, 11.1, 11.3).
    assert_eq!(
        hkdf_sha256(&c.ikm, &[], &c.info),
        hkdf_sha256(&c.ikm, &[0; 32], &c.info)
    );
    // Never the all-zero failure value of the first draft.
    assert_ne!(base, [0; 32]);
}

// ------------------------------------------------------------- RFC 8032

struct EdCase {
    secret: &'static str,
    public: &'static str,
    message: &'static str,
    signature: &'static str,
}

/// RFC 8032 section 7.1: TEST 1, TEST 2, TEST 3 and TEST SHA(abc) (the
/// 1023-byte TEST 1024 is left out).
const RFC8032: [EdCase; 4] = [
    EdCase {
        secret: "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        public: "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        message: "",
        signature: "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
    },
    EdCase {
        secret: "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
        public: "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        message: "72",
        signature: "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
    },
    EdCase {
        secret: "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
        public: "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
        message: "af82",
        signature: "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
    },
    EdCase {
        secret: "833fe62409237b9d62ec77587520911e9a759cec1d19755b7da901b96dca3d42",
        public: "ec172b93ad5e563bf4932c70e1245034c35467ef2efd4d64ebf819683467e2bf",
        // SHA-512("abc").
        message: "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
        signature: "dc2a4459e7369633a52b1bf277839a00201009a3efbf3ecb69bea2186c26b58909351fc9ac90b3ecfdfbc7c66431e0303dca179c138ac17ad9bef1177331a704",
    },
];

#[test]
fn rfc8032_ed25519_verifies() {
    for (i, c) in RFC8032.iter().enumerate() {
        assert!(
            ed25519_verify(&arr(c.public), &unhex(c.message), &arr(c.signature)),
            "vector {i}"
        );
    }
}

/// The secret keys derive the listed public keys and sign to exactly the
/// listed signatures (Ed25519 is deterministic, 5.1.6), through aws-lc-rs
/// directly: the vectors as typed are the RFC's, not merely self-consistent
/// with our verifier.
#[test]
fn rfc8032_secret_keys_derive_and_sign_the_vectors() {
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
    for (i, c) in RFC8032.iter().enumerate() {
        let k = Ed25519KeyPair::from_seed_unchecked(&unhex(c.secret)).unwrap();
        assert_eq!(k.public_key().as_ref(), unhex(c.public).as_slice(), "{i}");
        assert_eq!(
            k.sign(&unhex(c.message)).as_ref(),
            unhex(c.signature).as_slice(),
            "{i}"
        );
    }
}

/// The group order `L = 2^252 + 27742317777372353535851937790883648493`,
/// little-endian (RFC 8032 5.1).
const ORDER_L: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

/// `a + b` over 32 little-endian bytes (no overflow for `S + L`, both
/// below 2^253).
fn add_le(a: &[u8], b: &[u8; 32]) -> [u8; 32] {
    let mut out = [0; 32];
    let mut carry = 0u16;
    for i in 0..32 {
        let s = u16::from(a[i]) + u16::from(b[i]) + carry;
        out[i] = s as u8;
        carry = s >> 8;
    }
    assert_eq!(carry, 0);
    out
}

#[test]
fn ed25519_negatives() {
    let others: Vec<[u8; 32]> = RFC8032.iter().map(|c| arr(c.public)).collect();
    for (i, c) in RFC8032.iter().enumerate() {
        let public: [u8; 32] = arr(c.public);
        let m = unhex(c.message);
        let sig: [u8; 64] = arr(c.signature);
        // Wrong key.
        for (j, o) in others.iter().enumerate() {
            if i != j {
                assert!(!ed25519_verify(o, &m, &sig), "{i} under key {j}");
            }
        }
        // Altered message: each byte, an appended byte, a dropped byte.
        for j in 0..m.len().min(64) {
            let mut t = m.clone();
            t[j] ^= 1;
            assert!(!ed25519_verify(&public, &t, &sig), "{i}: message byte {j}");
        }
        let mut longer = m.clone();
        longer.push(0);
        assert!(!ed25519_verify(&public, &longer, &sig), "{i}: appended");
        if !m.is_empty() {
            assert!(!ed25519_verify(&public, &m[..m.len() - 1], &sig));
        }
        // Altered signature and key: every bit.
        for j in 0..64 {
            for bit in [0x01, 0x80] {
                let mut t = sig;
                t[j] ^= bit;
                assert!(!ed25519_verify(&public, &m, &t), "{i}: sig {j} {bit:#x}");
            }
        }
        for j in 0..32 {
            let mut k = public;
            k[j] ^= 1;
            assert!(!ed25519_verify(&k, &m, &sig), "{i}: key byte {j}");
        }
        // Non-canonical S: S + L satisfies the verification equation
        // ([S + L]B = [S]B) but aws-lc refuses S >= L (RFC 8032 5.1.7
        // step 1; aws-lc's `ed25519_verify_internal`).
        let mut malleable = sig;
        malleable[32..].copy_from_slice(&add_le(&sig[32..], &ORDER_L));
        assert_ne!(malleable, sig);
        assert!(
            !ed25519_verify(&public, &m, &malleable),
            "{i}: S + L must be refused"
        );
        // S = L exactly, and the top three bits of S set.
        let mut s_is_l = sig;
        s_is_l[32..].copy_from_slice(&ORDER_L);
        assert!(!ed25519_verify(&public, &m, &s_is_l));
        let mut high = sig;
        high[63] |= 0xe0;
        assert!(!ed25519_verify(&public, &m, &high));
    }
    // Garbage.
    assert!(!ed25519_verify(&[0xff; 32], b"", &[0xff; 64]));
    assert!(!ed25519_verify(&others[0], b"", &[0; 64]));
}

/// The trivial forgery under a small-order public key: with `A` the
/// identity and `R` the identity encoding, `S = 0` satisfies the
/// cofactorless equation for every message. aws-lc (through aws-lc-rs
/// directly) accepts it; `ed25519_verify` refuses every small-order key.
#[test]
fn ed25519_small_order_keys_are_refused() {
    let mut identity = [0u8; 32];
    identity[0] = 1;
    let mut forged = [0u8; 64];
    forged[0] = 1;
    let raw =
        aws_lc_rs::signature::UnparsedPublicKey::new(&aws_lc_rs::signature::ED25519, identity);
    for m in [&b""[..], b"any message", b"{\"svc\":\"tunnel\"}"] {
        assert!(
            raw.verify(m, &forged).is_ok(),
            "aws-lc accepts the identity-key forgery (if this changes, update the doc of ed25519_verify)"
        );
        assert!(!ed25519_verify(&identity, m, &forged));
    }
    // Every small-order encoding with both sign bits (checked by
    // computing [8]P for each; CRYPTO6 report).
    for hex in [
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0100000000000000000000000000000000000000000000000000000000000000",
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05",
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    ] {
        for sign in [0u8, 0x80] {
            let mut k: [u8; 32] = arr(hex);
            k[31] |= sign;
            // R = identity, S = 0; and R = the key itself, S = 0.
            let mut r_is_k = [0u8; 64];
            r_is_k[..32].copy_from_slice(&k);
            for sig in [forged, r_is_k] {
                assert!(!ed25519_verify(&k, b"m", &sig), "{hex} {sign:#x}");
            }
        }
    }
}
