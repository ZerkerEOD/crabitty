//! The golden fixtures of `tests/fixtures/` (shared with later packages):
//! URIs, short and recovery codes, proofs and signed statements, join
//! wraps, and the state files' bodies. Written once by the crate's
//! `regenerate_fixtures` test and cross-checked by an independent
//! implementation when they were made (see `WIRE.md`).

use std::path::{Path, PathBuf};

use hermitty_crypto::{KeyId, PublicKey, context};
use hermitty_pairing::*;
use serde_json::Value;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn load(name: &str) -> Value {
    let p = dir().join(name);
    serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "{s}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn arr<const N: usize>(v: &Value) -> [u8; N] {
    unhex(v.as_str().unwrap()).try_into().unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn full_uri(tail: &str) -> String {
    format!("{}:{tail}", hermitty_brand::PAIR_URI_SCHEME)
}

fn role(code: &str) -> Role {
    match code {
        "ro" => Role::ReadOnly,
        "rw" => Role::ReadWrite,
        "ad" => Role::Admin,
        _ => panic!("{code}"),
    }
}

#[test]
fn pairing_uris() {
    let f = load("uris.json");
    let valid = f["valid"].as_array().unwrap();
    assert!(valid.len() >= 4);
    for v in valid {
        let uri = full_uri(s(&v["uri"]));
        let u = PairUri::parse(&uri).unwrap_or_else(|e| panic!("{}: {e}", v["name"]));
        assert_eq!(u.daemon_key_id, KeyId(arr(&v["d"])));
        assert_eq!(u.daemon_name, s(&v["n"]));
        let e: Vec<String> = v["e"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| s(x).to_owned())
            .collect();
        assert_eq!(u.endpoints, e);
        match &u.broker {
            Some((b, t)) => {
                assert_eq!(b, s(&v["b"]));
                assert_eq!(t.to_bytes().to_vec(), unhex(s(&v["t"])));
            }
            None => assert!(v["b"].is_null() && v["t"].is_null()),
        }
        assert_eq!(u.inv_id, arr::<16>(&v["i"]));
        assert_eq!(u.secret, Secret::new(&unhex(s(&v["s"]))));
        assert_eq!(u.expires_ms, v["x"].as_u64().unwrap());
        assert_eq!(u.role, role(s(&v["r"])));
        match &u.join {
            Some(j) => assert_eq!(*j, Secret::new(&unhex(s(&v["j"])))),
            None => assert!(v["j"].is_null()),
        }
        assert_eq!(u.to_string(), uri, "one spelling: {}", v["name"]);
        assert!(uri.len() <= MAX_URI);
        // The secret never shows in Debug.
        let dbg = format!("{u:?}");
        assert!(
            !dbg.contains(
                s(&v["uri"])
                    .split("&s=")
                    .nth(1)
                    .unwrap()
                    .split('&')
                    .next()
                    .unwrap()
            )
        );
    }
    let invalid = f["invalid"].as_array().unwrap();
    assert!(invalid.len() >= 40);
    for v in invalid {
        let uri = full_uri(s(&v["uri"]));
        assert!(PairUri::parse(&uri).is_err(), "accepted: {}", v["name"]);
    }
    // Another scheme, or the scheme in another case.
    let first = full_uri(s(&valid[0]["uri"]));
    assert!(PairUri::parse(&first[1..]).is_err());
    assert!(PairUri::parse(&first.to_uppercase()).is_err());
    assert!(PairUri::parse(&format!(" {first}")).is_err());
    assert!(PairUri::parse(&format!("{first}\n")).is_err());
}

#[test]
fn join_uris() {
    let f = load("uris.json");
    for v in f["join_valid"].as_array().unwrap() {
        let uri = full_uri(s(&v["uri"]));
        let u = JoinUri::parse(&uri).unwrap_or_else(|e| panic!("{}: {e}", v["name"]));
        assert_eq!(u.sync_url, s(&v["m"]));
        assert_eq!(u.mailbox_id, arr::<16>(&v["i"]));
        assert_eq!(u.join, Secret::new(&unhex(s(&v["j"]))));
        assert_eq!(u.expires_ms, v["x"].as_u64().unwrap());
        assert_eq!(u.to_string(), uri);
        // Neither form parses as the other.
        assert!(PairUri::parse(&uri).is_err());
    }
    for v in f["join_invalid"].as_array().unwrap() {
        assert!(
            JoinUri::parse(&full_uri(s(&v["uri"]))).is_err(),
            "accepted: {}",
            v["name"]
        );
    }
    for v in f["valid"].as_array().unwrap() {
        assert!(JoinUri::parse(&full_uri(s(&v["uri"]))).is_err());
    }
}

#[test]
fn a_device_appends_the_join_secret() {
    // WP-0's note: the daemon builds the URI (`Invitation.uri`) and a
    // showing device that holds K_sync appends `&j=…`, the last
    // parameter. The result must parse with `join` set.
    let f = load("uris.json");
    let base = &f["valid"][0];
    assert!(base["j"].is_null());
    let mut uri = full_uri(s(&base["uri"]));
    let j = Secret::random(32).unwrap();
    let mut with = PairUri::parse(&uri).unwrap();
    with.join = Some(j.clone());
    {
        use base64::Engine as _;
        uri.push_str("&j=");
        uri.push_str(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(j.as_bytes()));
    }
    assert_eq!(uri, with.to_string());
    assert_eq!(PairUri::parse(&uri).unwrap().join, Some(j));
}

#[test]
fn short_and_recovery_codes() {
    let f = load("codes.json");
    for v in f["short_valid"].as_array().unwrap() {
        let inv = arr::<4>(&v["inv_prefix"]);
        let secret = arr::<16>(&v["secret"]);
        assert_eq!(short_code_encode(inv, &secret), s(&v["code"]));
        assert_eq!(short_code_decode(s(&v["code"])).unwrap(), (inv, secret));
        assert_eq!(s(&v["code"]).len(), SHORT_CODE_SYMBOLS + 6);
    }
    for v in f["short_typed"].as_array().unwrap() {
        let want = (arr::<4>(&v["inv_prefix"]), arr::<16>(&v["secret"]));
        assert_eq!(
            short_code_decode(s(&v["code"])).unwrap_or_else(|e| panic!("{}: {e}", v["name"])),
            want
        );
    }
    for v in f["short_invalid"].as_array().unwrap() {
        assert!(
            short_code_decode(s(&v["code"])).is_err(),
            "accepted: {}",
            v["name"]
        );
    }
    for v in f["recovery_valid"].as_array().unwrap() {
        let ns = arr::<16>(&v["ns"]);
        let epoch = u32::try_from(v["epoch"].as_u64().unwrap()).unwrap();
        let k = arr::<32>(&v["k_sync"]);
        assert_eq!(&*recovery_code_encode(&ns, epoch, &k), s(&v["code"]));
        let (n2, e2, k2) = recovery_code_decode(s(&v["code"])).unwrap();
        assert_eq!((n2, e2, *k2), (ns, epoch, k));
    }
    for v in f["recovery_invalid"].as_array().unwrap() {
        assert!(
            recovery_code_decode(s(&v["code"])).is_err(),
            "accepted: {}",
            v["name"]
        );
    }
}

fn key(v: &Value) -> PublicKey {
    PublicKey::from_sec1(&unhex(s(v))).unwrap()
}

#[test]
fn proofs_and_statements() {
    let f = load("proofs.json");
    let proofs = f["pair_proofs"].as_array().unwrap();
    assert_eq!(proofs.len(), 1);
    for v in f["short_proofs"].as_array().unwrap() {
        let inv = arr::<16>(&v["invitation_inv_id"]);
        let secret = arr::<32>(&v["invitation_secret"]);
        let req = arr::<16>(&v["request_inv_id"]);
        let dev = key(&v["device"]);
        let exp = arr::<32>(&v["exporter"]);
        let proof = arr::<32>(&v["proof"]);
        // The code carries inv_id[0..4] and secret[0..16].
        let (prefix, s16) = short_code_decode(s(&v["code"])).unwrap();
        assert_eq!((prefix, s16), short_form(&inv, &secret));
        assert_eq!(s16.to_vec(), unhex(s(&v["proof_secret"])));
        assert_eq!(short_inv_id(prefix), req);
        assert_eq!(&req[4..], &[0; 12]);
        assert_eq!(pair_proof_short(&s16, prefix, &dev, &exp), proof);
        assert!(pair_proof_short_verify(
            &inv, &secret, &req, &dev, &exp, &proof
        ));
        assert!(!pair_proof_verify(&secret, &inv, &dev, &exp, &proof));
        assert!(!pair_proof_short_verify(
            &inv, &secret, &inv, &dev, &exp, &proof
        ));
    }
    for v in proofs {
        let secret = unhex(s(&v["secret"]));
        let inv = arr::<16>(&v["inv_id"]);
        let dev = key(&v["device"]);
        let exp = arr::<32>(&v["exporter"]);
        let proof = arr::<32>(&v["proof"]);
        assert_eq!(pair_proof(&secret, &inv, &dev, &exp), proof);
        assert!(pair_proof_verify(&secret, &inv, &dev, &exp, &proof));
        let mut other = exp;
        other[31] ^= 1;
        // Another TLS session's exporter: the proof does not carry over.
        assert!(!pair_proof_verify(&secret, &inv, &dev, &other, &proof));
    }

    let with_ctx = |suffix: &Value, after: &Value| {
        let mut m = context::ctx(s(suffix));
        m.extend_from_slice(&unhex(s(after)));
        m
    };
    let e = &f["enroll_ssh"];
    let dev = key(&e["device"]);
    let daemon = KeyId(arr(&e["daemon_key_id"]));
    let nonce = arr::<32>(&e["nonce"]);
    assert_eq!(s(&e["suffix"]), context::sig::ENROLL_SSH);
    let m = enroll_ssh_message(&nonce, &daemon, &dev);
    assert_eq!(m, with_ctx(&e["suffix"], &e["message_after_context"]));
    assert!(enroll_ssh_verify(
        &nonce,
        &daemon,
        &dev,
        &unhex(s(&e["sig"]))
    ));

    let r = &f["rotate_device"];
    let daemon = KeyId(arr(&r["daemon_key_id"]));
    let old = KeyId(arr(&r["old_key_id"]));
    let new = key(&r["new"]);
    let exp = arr::<32>(&r["exporter"]);
    assert_eq!(s(&r["suffix"]), context::sig::ROTATE_DEVICE);
    let m = rotate_device_message(&daemon, &old, &new, &exp);
    assert_eq!(m, with_ctx(&r["suffix"], &r["message_after_context"]));
    let sig = unhex(s(&r["sig_new"]));
    assert!(rotate_device_verify(&daemon, &old, &new, &exp, &sig));
    assert!(!rotate_device_verify(&old, &daemon, &new, &exp, &sig));

    let q = &f["rotate_daemon"];
    let old = key(&q["old"]);
    let next = key(&q["next"]);
    assert_eq!(s(&q["suffix"]), context::sig::ROTATE_DAEMON);
    let m = rotate_daemon_message(&old.key_id(), &next.key_id());
    assert_eq!(m, with_ctx(&q["suffix"], &q["message_after_context"]));
    let (so, sn) = (unhex(s(&q["sig_old"])), unhex(s(&q["sig_next"])));
    assert!(daemon_rotation_verify(&old, &next, &so, &sn));
    assert!(!daemon_rotation_verify(&next, &old, &sn, &so));
}

#[test]
fn join_wraps() {
    let f = load("join_wraps.json");
    for v in f["valid"].as_array().unwrap() {
        let j = arr::<32>(&v["j"]);
        let id = arr::<16>(&v["aad_id"]);
        let wrap = unhex(s(&v["wrap"]));
        assert_eq!(wrap.len(), JOIN_WRAP_LEN);
        let (ns, epoch, k) = join_unwrap(&j, &id, &wrap).unwrap();
        assert_eq!(ns, arr::<16>(&v["ns"]));
        assert_eq!(u64::from(epoch), v["epoch"].as_u64().unwrap());
        assert_eq!(*k, arr::<32>(&v["k_sync"]));
        assert_eq!(&wrap[1..13], &unhex(s(&v["nonce"]))[..]);
        // Bound to j, to the id (inv_id or mailbox id) and to every byte.
        let mut j2 = j;
        j2[0] ^= 1;
        assert!(join_unwrap(&j2, &id, &wrap).is_none());
        let mut id2 = id;
        id2[15] ^= 1;
        assert!(join_unwrap(&j, &id2, &wrap).is_none());
        for i in 0..wrap.len() {
            let mut w = wrap.clone();
            w[i] ^= 0x80;
            assert!(join_unwrap(&j, &id, &w).is_none(), "byte {i}");
        }
    }
}

fn files(sub: &str) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir().join(sub))
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&p).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn registry_bodies() {
    let all = files("devices");
    assert!(all.len() > 20);
    for (name, body) in &all {
        let r = Registry::from_json(body);
        if name.starts_with("valid-") {
            let r = r.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(Registry::from_json(&r.to_json().unwrap()).unwrap(), r);
        } else {
            assert!(name.starts_with("invalid-"), "{name}");
            let e = r.err().unwrap_or_else(|| panic!("accepted: {name}"));
            assert!(matches!(e, PairError::Invalid(_)), "{name}: {e}");
        }
    }
    let full = Registry::from_json(&std::fs::read(dir().join("devices/valid-full.json")).unwrap())
        .unwrap();
    assert_eq!(full.devices.len(), 2);
    let phone = &full.devices[1];
    assert_eq!(phone.role, Role::Admin);
    assert_eq!(phone.platform, Platform::Android);
    assert!(phone.push.as_ref().is_some_and(|p| p.enabled));
    assert!(phone.next_key.is_some());
    assert_eq!(phone.added_by, full.devices[0].key_id().hex());
    assert!(full.daemon_rotation.is_some() && full.routing_id.is_some());
}

#[test]
fn known_daemon_bodies() {
    for (name, body) in &files("daemons") {
        let k = KnownDaemons::from_json(body);
        if name.starts_with("valid") {
            let k = k.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(KnownDaemons::from_json(&k.to_json().unwrap()).unwrap(), k);
        } else {
            assert!(k.is_err(), "accepted: {name}");
        }
    }
}
