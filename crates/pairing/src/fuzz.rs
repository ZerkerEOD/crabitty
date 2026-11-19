//! Fuzz target bodies (spec 23.4), shared by the cargo-fuzz binaries in
//! `fuzz/` and the crate's stable replay test over `fuzz/seeds/` and
//! `fuzz/regressions/`. Each body must never panic on any input; the
//! `assert!`s are the properties a finding breaks.

use crate::{
    JoinUri, KnownDaemons, PairUri, Registry, join_unwrap, recovery_code_decode,
    recovery_code_encode, short_code_decode, short_code_encode,
};

/// Both URI parsers, on the input as given and with `<PAIR_URI_SCHEME>:`
/// in front (so seeds and the fuzzer's mutations carry no product name
/// and spend no time on the scheme); an accepted URI re-encodes to the
/// same text and parses to the same value.
pub fn pair_uri(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    uri_once(s);
    uri_once(&format!("{}:{s}", crabitty_brand::PAIR_URI_SCHEME));
}

fn uri_once(s: &str) {
    if let Ok(u) = PairUri::parse(s) {
        let e = u.to_string();
        assert_eq!(e, s, "a pairing URI has one spelling");
        assert_eq!(PairUri::parse(&e).ok(), Some(u));
    }
    if let Ok(u) = JoinUri::parse(s) {
        let e = u.to_string();
        assert_eq!(e, s, "a join URI has one spelling");
        assert_eq!(JoinUri::parse(&e).ok(), Some(u));
    }
}

/// Both code decoders on the input as text; and the input's first bytes
/// encoded as a short code and a recovery code, which must decode back.
pub fn short_code(data: &[u8]) {
    if let Ok(s) = std::str::from_utf8(data) {
        if let Ok((inv, secret)) = short_code_decode(s) {
            let again = short_code_encode(inv, &secret);
            assert_eq!(short_code_decode(&again).ok(), Some((inv, secret)));
        }
        if let Ok((ns, epoch, k)) = recovery_code_decode(s) {
            let again = recovery_code_encode(&ns, epoch, &k);
            let back = recovery_code_decode(&again).ok();
            assert!(back.is_some_and(|(n2, e2, k2)| n2 == ns && e2 == epoch && *k2 == *k));
        }
    }
    if data.len() >= 20 {
        let mut inv = [0; 4];
        inv.copy_from_slice(&data[..4]);
        let mut secret = [0; 16];
        secret.copy_from_slice(&data[4..20]);
        let c = short_code_encode(inv, &secret);
        assert_eq!(short_code_decode(&c).ok(), Some((inv, secret)));
    }
    if data.len() >= 52 {
        let mut ns = [0; 16];
        ns.copy_from_slice(&data[..16]);
        let epoch = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let mut k = [0; 32];
        k.copy_from_slice(&data[20..52]);
        let c = recovery_code_encode(&ns, epoch, &k);
        let back = recovery_code_decode(&c).ok();
        assert!(back.is_some_and(|(n2, e2, k2)| n2 == ns && e2 == epoch && *k2 == k));
    }
}

/// Both state-file bodies (`devices.json` and `daemons.json`); an accepted
/// body re-encodes to a body that parses to the same value.
pub fn registry_file(data: &[u8]) {
    if let Ok(r) = Registry::from_json(data) {
        let again = r.to_json();
        assert!(again.is_ok(), "an accepted registry encodes");
        let back = again.ok().and_then(|b| Registry::from_json(&b).ok());
        assert_eq!(back, Some(r));
    }
    if let Ok(k) = KnownDaemons::from_json(data) {
        let again = k.to_json();
        assert!(again.is_ok(), "accepted known daemons encode");
        let back = again.ok().and_then(|b| KnownDaemons::from_json(&b).ok());
        assert_eq!(back, Some(k));
    }
}

/// The join wrap: the first 32 bytes are `j`, the next 16 the id, the
/// rest a wrap to open (which must fail unless it is genuine); then a
/// fresh wrap of values taken from the input must open to them, and only
/// with that `j` and id.
pub fn join_wrap(data: &[u8]) {
    if data.len() < 48 {
        return;
    }
    let mut j = [0; 32];
    j.copy_from_slice(&data[..32]);
    let mut id = [0; 16];
    id.copy_from_slice(&data[32..48]);
    let _ = join_unwrap(&j, &id, &data[48..]);

    let mut ns = [0; 16];
    let mut k = [0; 32];
    for (i, b) in data[48..].iter().take(48).enumerate() {
        if i < 16 {
            ns[i] = *b;
        } else {
            k[i - 16] = *b;
        }
    }
    let epoch = u32::try_from(data.len()).unwrap_or(u32::MAX);
    let w = crate::join_wrap(&j, &id, &ns, epoch, &k);
    let opened = join_unwrap(&j, &id, &w);
    assert!(opened.is_some_and(|(n2, e2, k2)| n2 == ns && e2 == epoch && *k2 == k));
    let mut other = id;
    other[0] ^= 1;
    assert!(join_unwrap(&j, &other, &w).is_none());
}
