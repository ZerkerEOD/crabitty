//! Known answers, cross-verification fixtures and tampering (spec 15.3,
//! 16.5, 26.3 WP-CRYPTO). ECDSA is randomised, so signature fixtures are
//! verification fixtures: Go's signatures verify here, ours are checked
//! by Go (`fixtures/ecdsa_aws_lc.txt`), and no test compares signature
//! bytes.

use std::collections::HashMap;

use hermitty_crypto::{
    HashChain, Identity, KeyId, KeyStore, MemoryKeyStore, NONCE_LEN, PublicKey, SEAL_OVERHEAD,
    SIGNATURE_LEN, open, seal, seal_with_nonce, sha256, verify,
};

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn lines(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.split_whitespace().collect())
}

struct Samples {
    public: Vec<u8>,
    pkcs8: Option<Vec<u8>>,
    sigs: Vec<(Vec<u8>, Vec<u8>)>,
}

fn samples(text: &str) -> Samples {
    let mut s = Samples {
        public: Vec::new(),
        pkcs8: None,
        sigs: Vec::new(),
    };
    for l in lines(text) {
        match l[0] {
            "public" => s.public = unhex(l[1]),
            "pkcs8" => s.pkcs8 = Some(unhex(l[1])),
            "sig" => s.sigs.push((
                if l[1] == "-" { Vec::new() } else { unhex(l[1]) },
                unhex(l[2]),
            )),
            other => panic!("unknown fixture line {other}"),
        }
    }
    assert!(!s.sigs.is_empty());
    s
}

fn aead_cases() -> HashMap<String, HashMap<String, Vec<u8>>> {
    let mut out: HashMap<String, HashMap<String, Vec<u8>>> = HashMap::new();
    for l in lines(include_str!("fixtures/chacha20_poly1305.txt")) {
        out.entry(l[0].to_owned())
            .or_default()
            .insert(l[1].to_owned(), unhex(l[2]));
    }
    out
}

fn sig(b: &[u8]) -> [u8; SIGNATURE_LEN] {
    b.try_into().expect("64-byte signature")
}

fn check_samples(s: &Samples) {
    let k = PublicKey::from_sec1(&s.public).expect("fixture key on the curve");
    let other = Identity::generate().unwrap().public();
    for (m, sg) in &s.sigs {
        let sg = sig(sg);
        assert!(verify(&k, m, &sg), "fixture signature verifies");
        assert!(!verify(&other, m, &sg), "another key");
        // Every bit of the signature matters.
        for i in 0..SIGNATURE_LEN {
            for bit in [0x01, 0x80] {
                let mut t = sg;
                t[i] ^= bit;
                assert!(!verify(&k, m, &t), "signature byte {i} bit {bit:#x}");
            }
        }
        // So does every byte of the message, and its length.
        for i in 0..m.len().min(64) {
            let mut t = m.clone();
            t[i] ^= 1;
            assert!(!verify(&k, &t, &sg), "message byte {i}");
        }
        let mut longer = m.clone();
        longer.push(0);
        assert!(!verify(&k, &longer, &sg));
        if !m.is_empty() {
            assert!(!verify(&k, &m[..m.len() - 1], &sg));
        }
    }
}

#[test]
fn go_signatures_verify_and_tampering_fails() {
    check_samples(&samples(include_str!("fixtures/ecdsa_go.txt")));
}

#[test]
fn our_samples_verify() {
    check_samples(&samples(include_str!("fixtures/ecdsa_aws_lc.txt")));
}

#[test]
fn go_pkcs8_imports_and_signs() {
    let s = samples(include_str!("fixtures/ecdsa_go.txt"));
    let id = Identity::from_pkcs8(&s.pkcs8.expect("pkcs8 line")).unwrap();
    assert_eq!(id.public().sec1().as_slice(), s.public.as_slice());
    assert_eq!(id.key_id(), KeyId::of_sec1(&id.public().sec1()));
    let m = b"signed by the imported key";
    assert!(verify(
        &PublicKey::from_sec1(&s.public).unwrap(),
        m,
        &id.sign(m)
    ));
}

/// Prints signatures made here, for Go to verify (`fixtures/ecdsa_aws_lc.txt`
/// was written by this and checked with Go's `ecdsa.Verify`).
#[test]
#[ignore = "generator for fixtures/ecdsa_aws_lc.txt"]
fn print_samples_for_go() {
    let id = Identity::generate().unwrap();
    println!("public {}", hex(&id.public().sec1()));
    for m in [&b""[..], b"abc", "relay request ".repeat(100).as_bytes()] {
        let h = if m.is_empty() { "-".into() } else { hex(m) };
        println!("sig {h} {}", hex(&id.sign(m)));
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn sign_verify_and_pkcs8_round_trip() {
    let id = Identity::generate().unwrap();
    let der = hermitty_crypto::zeroize::Zeroizing::new(id.pkcs8());
    assert!(!der.is_empty());
    let back = Identity::from_pkcs8(&der).unwrap();
    assert_eq!(back.public(), id.public());
    assert_eq!(back.key_id(), id.key_id());
    let m = b"message";
    let s1 = id.sign(m);
    let s2 = back.sign(m);
    assert!(verify(&id.public(), m, &s2));
    assert!(verify(&back.public(), m, &s1));
    assert_ne!(s1, s2, "ECDSA here is randomised");
    assert!(!verify(&id.public(), m, &[0; SIGNATURE_LEN]));
    assert!(!verify(&id.public(), m, &[0xff; SIGNATURE_LEN]));
    // Two identities differ.
    assert_ne!(Identity::generate().unwrap().key_id(), id.key_id());
}

#[test]
fn pkcs8_refusals() {
    let id = Identity::generate().unwrap();
    let der = id.pkcs8();
    assert!(Identity::from_pkcs8(&[]).is_err());
    assert!(Identity::from_pkcs8(&der[..der.len() - 1]).is_err());
    let mut trailing = der.clone();
    trailing.push(0);
    assert!(Identity::from_pkcs8(&trailing).is_err());
    let mut garbled = der.clone();
    garbled[0] ^= 0xff;
    assert!(Identity::from_pkcs8(&garbled).is_err());
    // Another curve is refused.
    let p384 = aws_lc_rs::signature::EcdsaKeyPair::generate_pkcs8(
        &aws_lc_rs::signature::ECDSA_P384_SHA384_FIXED_SIGNING,
        &aws_lc_rs::rand::SystemRandom::new(),
    )
    .unwrap();
    assert!(Identity::from_pkcs8(p384.as_ref()).is_err());
    // Another algorithm too.
    let ed =
        aws_lc_rs::signature::Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new())
            .unwrap();
    assert!(Identity::from_pkcs8(ed.as_ref()).is_err());
}

#[test]
fn points_off_the_curve_are_refused() {
    let s = samples(include_str!("fixtures/ecdsa_go.txt"));
    let good: [u8; 65] = s.public.as_slice().try_into().unwrap();
    assert!(PublicKey::from_sec1(&good).is_ok());
    let mut off = good;
    off[64] ^= 1;
    assert!(
        PublicKey::from_sec1(&off).is_err(),
        "y changed: off the curve"
    );
    let mut x_off = good;
    x_off[1] ^= 1;
    assert!(PublicKey::from_sec1(&x_off).is_err(), "x changed");
    // Coordinates at or above the field prime p.
    let p = unhex("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff");
    let mut at_p = good;
    at_p[1..33].copy_from_slice(&p);
    assert!(PublicKey::from_sec1(&at_p).is_err());
    let mut ones = [0xffu8; 65];
    ones[0] = 4;
    assert!(PublicKey::from_sec1(&ones).is_err());
    let mut zero = [0u8; 65];
    zero[0] = 4;
    assert!(PublicKey::from_sec1(&zero).is_err());
    // Other encodings and lengths.
    let mut compressed = good[..33].to_vec();
    compressed[0] = 2 + (good[64] & 1);
    assert!(PublicKey::from_sec1(&compressed).is_err());
    let mut hybrid = good;
    hybrid[0] = 6;
    assert!(PublicKey::from_sec1(&hybrid).is_err());
    assert!(PublicKey::from_sec1(&good[..64]).is_err());
    let mut long = good.to_vec();
    long.push(0);
    assert!(PublicKey::from_sec1(&long).is_err());
    assert!(PublicKey::from_sec1(&[]).is_err());
}

#[test]
fn key_ids_are_sha256_prefixes() {
    let s = samples(include_str!("fixtures/ecdsa_go.txt"));
    let k = PublicKey::from_sec1(&s.public).unwrap();
    assert_eq!(k.key_id().0, sha256(&s.public)[..16]);
    assert_eq!(k.key_id().hex(), hex(&sha256(&s.public)[..16]));
    // SHA-256 known answers (FIPS 180-2 examples).
    assert_eq!(
        hex(&sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

fn notice_aad(handle: &[u8]) -> Vec<u8> {
    let mut a = format!("{} notice v1", hermitty_brand::PROTOCOL_CONTEXT).into_bytes();
    a.push(0);
    a.extend_from_slice(handle);
    a
}

fn key32(b: &[u8]) -> [u8; 32] {
    b.try_into().unwrap()
}

#[test]
fn seal_known_answers() {
    let cases = aead_cases();
    for (case, aad) in [
        ("rfc8439", cases["rfc8439"]["aad"].clone()),
        ("notice", notice_aad(&cases["notice"]["handle"])),
    ] {
        let c = &cases[case];
        let k = key32(&c["key"]);
        let nonce: [u8; NONCE_LEN] = c["nonce"].as_slice().try_into().unwrap();
        let sealed = seal_with_nonce(&k, &nonce, &aad, &c["plaintext"]);
        assert_eq!(sealed, c["sealed"], "{case}");
        assert_eq!(
            open(&k, &aad, &sealed).as_deref(),
            Some(&c["plaintext"][..])
        );
    }
}

#[test]
fn sealed_tampering_fails_closed() {
    let cases = aead_cases();
    let c = &cases["notice"];
    let k = key32(&c["key"]);
    let aad = notice_aad(&c["handle"]);
    let sealed = &c["sealed"];
    // Every byte: version, nonce, ciphertext, tag.
    for i in 0..sealed.len() {
        for bit in [0x01, 0x80] {
            let mut t = sealed.clone();
            t[i] ^= bit;
            assert_eq!(open(&k, &aad, &t), None, "sealed byte {i}");
        }
    }
    // Every length short of the whole.
    for n in 0..sealed.len() {
        assert_eq!(open(&k, &aad, &sealed[..n]), None, "truncated to {n}");
    }
    let mut longer = sealed.clone();
    longer.push(0);
    assert_eq!(open(&k, &aad, &longer), None);
    // The associated data: every byte (the context and the handle), and
    // its length.
    for i in 0..aad.len() {
        let mut a = aad.clone();
        a[i] ^= 1;
        assert_eq!(open(&k, &a, sealed), None, "aad byte {i}");
    }
    assert_eq!(open(&k, &aad[..aad.len() - 1], sealed), None);
    assert_eq!(open(&k, &[aad.as_slice(), &[0]].concat(), sealed), None);
    assert_eq!(open(&k, b"", sealed), None);
    // Another handle, another key.
    let mut other_handle = c["handle"].clone();
    other_handle[15] ^= 1;
    assert_eq!(open(&k, &notice_aad(&other_handle), sealed), None);
    let mut k2 = k;
    k2[31] ^= 1;
    assert_eq!(open(&k2, &aad, sealed), None);
    // Unknown versions.
    for v in [0x00, 0x02, 0xff] {
        let mut t = sealed.clone();
        t[0] = v;
        assert_eq!(open(&k, &aad, &t), None);
    }
}

#[test]
fn random_nonces() {
    let k = [7u8; 32];
    let aad = notice_aad(&[1; 16]);
    let a = seal(&k, &aad, b"same");
    let b = seal(&k, &aad, b"same");
    assert_ne!(a, b);
    assert_ne!(a[1..=NONCE_LEN], b[1..=NONCE_LEN]);
    assert_eq!(a.len(), SEAL_OVERHEAD + 4);
    assert_eq!(a[0], hermitty_crypto::SEAL_VERSION);
    assert_eq!(open(&k, &aad, &a).as_deref(), Some(&b"same"[..]));
    assert_eq!(open(&k, &aad, &b).as_deref(), Some(&b"same"[..]));
    let empty = seal(&k, &aad, b"");
    assert_eq!(empty.len(), SEAL_OVERHEAD);
    assert_eq!(open(&k, &aad, &empty).as_deref(), Some(&b""[..]));
}

#[test]
fn hash_chain_links_and_breaks() {
    let records: Vec<Vec<u8>> = (0..5).map(|i| format!("record {i}").into_bytes()).collect();
    let mut chain = HashChain::new([0; 32]);
    let mut log = Vec::new();
    for r in &records {
        let prev = chain.head();
        let h = chain.push(r);
        assert_eq!(h, sha256(r));
        assert_eq!(chain.head(), h);
        log.push((prev, r.clone()));
    }
    let view =
        |l: &[([u8; 32], Vec<u8>)]| l.iter().map(|(p, r)| (*p, r.clone())).collect::<Vec<_>>();
    let check = |l: &[([u8; 32], Vec<u8>)]| {
        HashChain::verify([0; 32], l.iter().map(|(p, r)| (*p, r.as_slice())))
    };
    assert_eq!(check(&log).unwrap(), chain);
    // A changed record breaks the next link.
    let mut t = view(&log);
    t[2].1[0] ^= 1;
    assert_eq!(check(&t), Err(3));
    // A changed predecessor breaks that record.
    let mut t = view(&log);
    t[1].0[0] ^= 1;
    assert_eq!(check(&t), Err(1));
    // Dropped, reordered and inserted records.
    let mut t = view(&log);
    t.remove(2);
    assert_eq!(check(&t), Err(2));
    let mut t = view(&log);
    t.swap(1, 2);
    assert_eq!(check(&t), Err(1));
    let mut t = view(&log);
    t.insert(3, (t[2].0, b"forged".to_vec()));
    assert_eq!(check(&t), Err(3));
    // A wrong start.
    assert_eq!(
        HashChain::verify([1; 32], log.iter().map(|(p, r)| (*p, r.as_slice()))),
        Err(0)
    );
    // `follow` leaves the chain unchanged when refused.
    let mut c = HashChain::new([0; 32]);
    assert!(c.follow(&[9; 32], b"x").is_err());
    assert_eq!(c.head(), [0; 32]);
    assert_eq!(c.follow(&[0; 32], b"x").unwrap(), sha256(b"x"));
}

#[test]
fn identities_are_created_once_and_never_overwritten() {
    let store = MemoryKeyStore::default();
    let a = Identity::load_or_create(&store, "svc", "identity").unwrap();
    let b = Identity::load_or_create(&store, "svc", "identity").unwrap();
    assert_eq!(a.public(), b.public());
    // A corrupt stored key is an error and stays as it is.
    store.put("svc", "bad", b"not a key").unwrap();
    assert!(Identity::load_or_create(&store, "svc", "bad").is_err());
    assert_eq!(store.get("svc", "bad").unwrap().unwrap(), b"not a key");
    store.delete("svc", "identity").unwrap();
    assert_eq!(store.get("svc", "identity").unwrap(), None);
}

#[cfg(unix)]
#[test]
fn keychain_store_over_the_file_backend() {
    use hermitty_crypto::KeychainStore;
    use hermitty_keychain::Keychain as _;
    use hermitty_keychain::file::FileStore;

    let dir = std::env::temp_dir().join(format!("crypto-ks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = KeychainStore::new(Box::new(FileStore::new(&dir)));
    assert_eq!(store.get("svc", "k").unwrap(), None);
    let bytes: Vec<u8> = (0..=255).collect();
    store.put("svc", "k", &bytes).unwrap();
    assert_eq!(store.get("svc", "k").unwrap().unwrap(), bytes);
    // Kept as lowercase hex text.
    let text = FileStore::new(&dir).get("svc", "k").unwrap().unwrap();
    assert_eq!(text, hex(&bytes));
    // A value that is not exactly that is an error, not a key.
    FileStore::new(&dir).set("svc", "k", "ABCD").unwrap();
    assert!(store.get("svc", "k").is_err());
    FileStore::new(&dir).set("svc", "k", "abc").unwrap();
    assert!(store.get("svc", "k").is_err());
    // An identity round trip through the store.
    let id = Identity::load_or_create(&store, "svc", "id").unwrap();
    let again = Identity::load_or_create(&store, "svc", "id").unwrap();
    assert_eq!(id.public(), again.public());
    store.delete("svc", "id").unwrap();
    store.delete("svc", "id").unwrap();
    assert_eq!(store.get("svc", "id").unwrap(), None);
    let _ = std::fs::remove_dir_all(&dir);
}
