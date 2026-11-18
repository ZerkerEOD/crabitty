//! Writes the golden fixtures under `tests/fixtures/` (run once, by hand:
//! `cargo test -p <this crate> --lib regenerate_fixtures -- --ignored`).
//! The keys are throw-away keys generated at that run; the committed
//! files are the reference, checked by `tests/fixtures.rs`.
//!
//! The URI strings in the fixtures start after `<PAIR_URI_SCHEME>:` and
//! the signed messages after their context string, so no product name
//! is written into a fixture; the tests prepend the brand constants.

use std::path::{Path, PathBuf};

use hermitty_broker_client::Ticket;
use hermitty_crypto::{Identity, context};
use serde_json::{Value, json};

use crate::*;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn b64(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn write(name: &str, v: &Value) {
    let p = dir().join(name);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut s = serde_json::to_string_pretty(v).unwrap();
    s.push('\n');
    std::fs::write(p, s).unwrap();
}

fn tail(uri: &str) -> String {
    uri.strip_prefix(hermitty_brand::PAIR_URI_SCHEME)
        .unwrap()
        .strip_prefix(':')
        .unwrap()
        .to_owned()
}

fn pair_json(u: &PairUri) -> Value {
    json!({
        "uri": tail(&u.to_string()),
        "d": hex(&u.daemon_key_id.0),
        "n": u.daemon_name,
        "e": u.endpoints,
        "b": u.broker.as_ref().map(|(b, _)| b.clone()),
        "t": u.broker.as_ref().map(|(_, t)| hex(&t.to_bytes())),
        "i": hex(&u.inv_id),
        "s": hex(u.secret.as_bytes()),
        "x": u.expires_ms,
        "r": crate::uri::role_code(u.role),
        "j": u.join.as_ref().map(|j| hex(j.as_bytes())),
    })
}

fn pattern<const N: usize>(seed: u8) -> [u8; N] {
    let mut b = [0u8; N];
    for (i, x) in b.iter_mut().enumerate() {
        *x = seed
            .wrapping_mul(31)
            .wrapping_add((i as u8).wrapping_mul(7));
    }
    b
}

fn uris(daemon: &Identity) {
    let ticket = Ticket::sign(daemon, 1, pattern(9), 1_763_400_000_000).unwrap();
    let base = PairUri {
        daemon_key_id: daemon.key_id(),
        daemon_name: "build box".into(),
        endpoints: vec!["100.64.0.7:7420".into(), "[fd00::7]:7420".into()],
        broker: None,
        inv_id: pattern(1),
        secret: Secret::new(&pattern::<32>(2)),
        expires_ms: 1_763_300_120_000,
        role: Role::ReadWrite,
        join: None,
    };
    let broker_only = PairUri {
        endpoints: vec![],
        broker: Some(("https://broker.example/v1".into(), ticket)),
        role: Role::ReadOnly,
        ..base.clone()
    };
    let both_join = PairUri {
        daemon_name: "B\u{fc}ro-Rechner".into(),
        endpoints: vec!["192.168.1.20:7420".into()],
        broker: Some(("http://10.0.0.5:8080".into(), ticket)),
        role: Role::Admin,
        join: Some(Secret::new(&pattern::<32>(3))),
        ..base.clone()
    };
    let minimal = PairUri {
        daemon_name: String::new(),
        endpoints: vec!["127.0.0.1:1".into()],
        expires_ms: 0,
        ..base.clone()
    };
    let four = PairUri {
        endpoints: vec![
            "10.0.0.1:7420".into(),
            "10.0.0.2:7420".into(),
            "[2001:db8::1]:7420".into(),
            "[::ffff:10.0.0.3]:7420".into(),
        ],
        ..base.clone()
    };
    let valid: Vec<Value> = [
        ("direct endpoints, read-write", &base),
        ("broker only, read-only", &broker_only),
        ("both routes, admin, UTF-8 name, join secret", &both_join),
        ("empty name, expiry 0", &minimal),
        ("four endpoints", &four),
    ]
    .iter()
    .map(|(n, u)| {
        let mut v = pair_json(u);
        v["name"] = json!(n);
        v
    })
    .collect();

    let b = tail(&base.to_string());
    let bo = tail(&broker_only.to_string());
    let rep = |from: &str, to: &str| {
        assert!(b.contains(from), "{from}");
        b.replacen(from, to, 1)
    };
    let d_param = b.split('&').next().unwrap().to_owned();
    let s_param = b
        .split('&')
        .find(|p| p.starts_with("s="))
        .unwrap()
        .to_owned();
    let i_param = b
        .split('&')
        .find(|p| p.starts_with("i="))
        .unwrap()
        .to_owned();
    let mut d_bad_bits = d_param.clone();
    // The last character of a 16-byte value carries 2 data bits and 4
    // zero bits: a non-zero trailing bit is another spelling.
    let last = d_bad_bits.pop().unwrap();
    let alt = if last == 'B' { 'C' } else { 'B' };
    d_bad_bits.push(alt);
    let long_name = format!("n={}", "a".repeat(65));
    let mut invalid: Vec<(&str, String)> = vec![
        ("empty", String::new()),
        ("version 2", b.replacen("v1?", "v2?", 1)),
        ("no query mark", b.replacen("v1?", "v1", 1)),
        ("unknown parameter", format!("{b}&z=1")),
        ("trailing ampersand", format!("{b}&")),
        ("parameter without =", format!("{b}&j")),
        ("repeated parameter", format!("{b}&r=rw")),
        ("order: i before d", {
            let mut parts: Vec<&str> = b.strip_prefix("v1?").unwrap().split('&').collect();
            let i = parts.iter().position(|p| p.starts_with("i=")).unwrap();
            parts.swap(0, i);
            format!("v1?{}", parts.join("&"))
        }),
        ("missing secret", b.replacen(&format!("&{s_param}"), "", 1)),
        ("missing name", rep("&n=build%20box", "")),
        (
            "no route",
            rep("&e=100.64.0.7%3A7420,%5Bfd00%3A%3A7%5D%3A7420", ""),
        ),
        ("b without t", {
            let t = bo.split('&').find(|p| p.starts_with("t=")).unwrap();
            bo.replacen(&format!("&{t}"), "", 1)
        }),
        ("t without b", {
            let bp = bo.split('&').find(|p| p.starts_with("b=")).unwrap();
            bo.replacen(&format!("&{bp}"), "", 1)
        }),
        (
            "d 15 bytes",
            b.replacen(&d_param, &d_param[..d_param.len() - 2], 1),
        ),
        (
            "d with padding",
            b.replacen(&d_param, &format!("{d_param}=="), 1),
        ),
        (
            "d with non-zero trailing bits",
            b.replacen(&d_param, &d_bad_bits, 1),
        ),
        (
            "d in standard base64 alphabet",
            b.replacen(&d_param, "d=+/+/+/+/+/+/+/+/+/+/+w", 1),
        ),
        (
            "secret 31 bytes",
            b.replacen(&s_param, "s=AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg", 1),
        ),
        (
            "invitation id 17 bytes",
            b.replacen(&i_param, "i=AQEBAQEBAQEBAQEBAQEBAQE", 1),
        ),
        (
            "join secret 16 bytes",
            format!("{b}&j=AQEBAQEBAQEBAQEBAQEBAQ"),
        ),
        ("name: lower-case escape", rep("build%20box", "build%2fbox")),
        (
            "name: escaped unreserved character",
            rep("build%20box", "build%41box"),
        ),
        ("name: raw space", rep("build%20box", "build box")),
        (
            "name: raw reserved character",
            rep("build%20box", "build/box"),
        ),
        ("name: truncated escape", rep("build%20box", "build%2")),
        ("name: over 64 bytes", rep("n=build%20box", &long_name)),
        ("name: control character", rep("build%20box", "build%07box")),
        (
            "name: bidirectional override",
            rep("build%20box", "build%E2%80%AEbox"),
        ),
        ("name: not UTF-8", rep("build%20box", "build%FFbox")),
        (
            "endpoint: host name",
            rep("100.64.0.7%3A7420", "box.lan%3A7420"),
        ),
        (
            "endpoint: non-canonical IPv6",
            rep("%5Bfd00%3A%3A7%5D", "%5Bfd00%3A0%3A%3A7%5D"),
        ),
        (
            "endpoint: port 0",
            rep("100.64.0.7%3A7420", "100.64.0.7%3A0"),
        ),
        (
            "endpoint: unspecified address",
            rep("100.64.0.7%3A7420", "0.0.0.0%3A7420"),
        ),
        ("endpoint: no port", rep("100.64.0.7%3A7420", "100.64.0.7")),
        (
            "endpoint: leading zero",
            rep("100.64.0.7%3A7420", "100.64.0.07%3A7420"),
        ),
        (
            "endpoint: empty list",
            rep("e=100.64.0.7%3A7420,%5Bfd00%3A%3A7%5D%3A7420", "e="),
        ),
        (
            "endpoint: empty element",
            rep("%5Bfd00%3A%3A7%5D%3A7420", ""),
        ),
        (
            "endpoint: five",
            rep(
                "e=100.64.0.7%3A7420,%5Bfd00%3A%3A7%5D%3A7420",
                "e=10.0.0.1%3A1,10.0.0.2%3A1,10.0.0.3%3A1,10.0.0.4%3A1,10.0.0.5%3A1",
            ),
        ),
        (
            "expiry: leading zero",
            rep("x=1763300120000", "x=01763300120000"),
        ),
        ("expiry: sign", rep("x=1763300120000", "x=+1763300120000")),
        (
            "expiry: over u64",
            rep("x=1763300120000", "x=18446744073709551616"),
        ),
        ("expiry: empty", rep("x=1763300120000", "x=")),
        ("role: upper case", rep("r=rw", "r=RW")),
        ("role: unknown", rep("r=rw", "r=rx")),
        (
            "join secret before the role",
            rep(
                "&r=rw",
                "&j=AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM&r=rw",
            ),
        ),
        ("over 1 024 bytes", format!("{b}{}", "&z=0".repeat(260))),
        (
            "broker URL with a credential",
            bo.replacen("b=https%3A%2F%2Fbroker", "b=https%3A%2F%2Fkey%40broker", 1),
        ),
        (
            "broker URL: plain http to a public address",
            bo.replacen(
                "b=https%3A%2F%2Fbroker.example",
                "b=http%3A%2F%2Fbroker.example",
                1,
            ),
        ),
        (
            "broker URL: another scheme",
            bo.replacen("b=https", "b=ftp", 1),
        ),
    ];
    // A ticket of another version.
    let mut tb = ticket.to_bytes();
    tb[0] = 2;
    let t_param = bo
        .split('&')
        .find(|p| p.starts_with("t="))
        .unwrap()
        .to_owned();
    invalid.push((
        "ticket: unknown version",
        bo.replacen(&t_param, &format!("t={}", b64(&tb)), 1),
    ));
    invalid.push((
        "ticket: 105 bytes",
        bo.replacen(&t_param, &format!("t={}", b64(&tb[..105])), 1),
    ));
    let invalid: Vec<Value> = invalid
        .into_iter()
        .map(|(n, u)| json!({ "name": n, "uri": u }))
        .collect();

    let join = JoinUri {
        sync_url: "https://sync.example/base".into(),
        mailbox_id: pattern(4),
        join: Secret::new(&pattern::<32>(5)),
        expires_ms: 1_763_300_600_000,
    };
    let join_local = JoinUri {
        sync_url: "http://127.0.0.1:8443".into(),
        ..join.clone()
    };
    let jv = |n: &str, u: &JoinUri| {
        json!({
            "name": n,
            "uri": tail(&u.to_string()),
            "m": u.sync_url,
            "i": hex(&u.mailbox_id),
            "j": hex(u.join.as_bytes()),
            "x": u.expires_ms,
        })
    };
    let jt = tail(&join.to_string());
    let join_invalid: Vec<Value> = [
        ("k is not join", jt.replacen("k=join", "k=pair", 1)),
        ("k missing", jt.replacen("k=join&", "", 1)),
        ("x missing", jt.split("&x=").next().unwrap().to_owned()),
        (
            "sync URL with a credential",
            jt.replacen("m=https%3A%2F%2Fsync", "m=https%3A%2F%2Fkey%40sync", 1),
        ),
        (
            "sync URL with a query",
            jt.replacen("%2Fbase", "%2Fbase%3Fa%3D1", 1),
        ),
        ("mailbox id 15 bytes", {
            let i = jt.split('&').find(|p| p.starts_with("i=")).unwrap();
            jt.replacen(i, &i[..i.len() - 2], 1)
        }),
        ("a pairing URI's parameter", format!("{jt}&r=rw")),
    ]
    .iter()
    .map(|(n, u)| json!({ "name": n, "uri": u }))
    .collect();

    write(
        "uris.json",
        &json!({
            "about": "Pairing URIs (Phase 6 spec 7.2) and re-join URIs (11.3). Each `uri` follows `<PAIR_URI_SCHEME>:` (the brand constant, prepended by the test). Every valid entry parses to the listed fields (binary values in lowercase hex) and re-encodes to the same text; every invalid entry is refused. Tickets are signed by a throw-away key.",
            "valid": valid,
            "invalid": invalid,
            "join_valid": [jv("https with a path", &join), jv("plain http to loopback", &join_local)],
            "join_invalid": join_invalid,
        }),
    );
}

fn codes() {
    let cases: [([u8; 4], [u8; 16]); 4] = [
        ([0; 4], [0; 16]),
        ([0xff; 4], [0xff; 16]),
        ([0xde, 0xad, 0xbe, 0xef], pattern(6)),
        ([1, 2, 3, 4], pattern(7)),
    ];
    let valid: Vec<Value> = cases
        .iter()
        .map(|(inv, s)| {
            let code = short_code_encode(*inv, s);
            json!({ "inv_prefix": hex(inv), "secret": hex(s), "code": code })
        })
        .collect();
    let c = short_code_encode([1, 2, 3, 4], &pattern(7));
    let flat = c.replace('-', "");
    let typed: Vec<Value> = [
        ("lower case", c.to_ascii_lowercase()),
        ("no hyphens", flat.clone()),
        ("hyphens anywhere", flat.chars().flat_map(|ch| [ch, '-']).collect::<String>()),
        ("O for 0, I and L for 1", c.replace('0', "O").replace('1', "I")),
        ("l for 1", c.replace('1', "l")),
    ]
    .iter()
    .map(|(n, s)| json!({ "name": n, "code": s, "inv_prefix": "01020304", "secret": hex(&pattern::<16>(7)) }))
    .collect();
    let mut wrong_check = flat.clone().into_bytes();
    let last = wrong_check.len() - 1;
    wrong_check[last] = if wrong_check[last] == b'0' {
        b'1'
    } else {
        b'0'
    };
    let mut data_u = flat.clone().into_bytes();
    data_u[0] = b'U';
    let mut data_star = flat.clone().into_bytes();
    data_star[3] = b'*';
    let mut subst = flat.clone().into_bytes();
    subst[10] = if subst[10] == b'A' { b'B' } else { b'A' };
    let s = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let invalid: Vec<Value> = [
        ("empty", String::new()),
        ("32 symbols", flat[..32].to_owned()),
        ("34 symbols", format!("{flat}0")),
        ("wrong check symbol", s(wrong_check)),
        ("one data symbol changed", s(subst)),
        ("U as a data symbol", s(data_u)),
        ("* as a data symbol", s(data_star)),
        ("space", format!("{} {}", &c[..5], &c[6..])),
        ("non-ASCII", format!("{}\u{c4}", &flat[..32])),
        ("over 80 bytes", format!("{c}{}", "-".repeat(60))),
    ]
    .iter()
    .map(|(n, code)| json!({ "name": n, "code": code }))
    .collect();

    let rec = recovery_code_encode(&pattern(8), 3, &pattern(9));
    let rflat = rec.replace('-', "");
    // The last data symbol carries 1 data bit and 4 zero pad bits: set a
    // pad bit and write the check symbol that matches, so only the pad
    // rule refuses it.
    const SYM: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    const CHECK: &[u8; 37] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ*~$=U";
    let mut vals: Vec<u32> = rflat
        .bytes()
        .take(84)
        .map(|c| SYM.iter().position(|&a| a == c).unwrap() as u32)
        .collect();
    vals[83] ^= 1;
    let check = vals.iter().fold(0u32, |r, v| (r * 32 + v) % 37);
    let mut pad: Vec<u8> = vals.iter().map(|&v| SYM[v as usize]).collect();
    pad.push(CHECK[check as usize]);
    write(
        "codes.json",
        &json!({
            "about": "Short codes (Phase 6 spec 7.6: inv_id[0..4] and a 16-byte secret, 33 Crockford Base32 symbols with a mod-37 check symbol, groups of five) and recovery codes (11.3: ns, epoch, K_sync; 85 symbols). Valid entries encode to `code` and decode back; `typed` spellings decode to the same values; invalid entries are refused.",
            "short_valid": valid,
            "short_typed": typed,
            "short_invalid": invalid,
            "recovery_valid": [{
                "ns": hex(&pattern::<16>(8)), "epoch": 3, "k_sync": hex(&pattern::<32>(9)), "code": rec.as_str()
            }],
            "recovery_invalid": [
                { "name": "non-zero pad bits", "code": String::from_utf8(pad).unwrap() },
                { "name": "84 symbols", "code": &rflat[..84] },
                { "name": "a short code", "code": c },
            ],
        }),
    );
}

fn proofs() {
    let device = Identity::generate().unwrap();
    let daemon = Identity::generate().unwrap();
    let next_daemon = Identity::generate().unwrap();
    let new_device = Identity::generate().unwrap();
    let dev_pub = device.public();
    let after = |m: &[u8], suffix: &str| hex(&m[context::ctx(suffix).len()..]);

    let inv: [u8; 16] = pattern(10);
    let exporter: [u8; 32] = pattern(11);
    let s32: [u8; 32] = pattern(12);
    let pair = |secret: &[u8]| {
        json!({
            "secret": hex(secret),
            "inv_id": hex(&inv),
            "device": hex(&dev_pub.sec1()),
            "exporter": hex(&exporter),
            "proof": hex(&pair_proof(secret, &inv, &dev_pub, &exporter)),
        })
    };

    // The short form (7.6, as amended): the code carries inv_id[0..4] and
    // secret[0..16]; the request and the proof use the prefix followed by
    // twelve zero bytes.
    let short = |secret: &[u8; 32]| {
        let (prefix, s16) = short_form(&inv, secret);
        let req = short_inv_id(prefix);
        json!({
            "invitation_inv_id": hex(&inv),
            "invitation_secret": hex(secret),
            "code": short_code_encode(prefix, &s16),
            "request_inv_id": hex(&req),
            "proof_secret": hex(&s16),
            "device": hex(&dev_pub.sec1()),
            "exporter": hex(&exporter),
            "proof": hex(&pair_proof_short(&s16, prefix, &dev_pub, &exporter)),
        })
    };

    let nonce: [u8; 32] = pattern(14);
    let enroll = enroll_ssh_message(&nonce, &daemon.key_id(), &dev_pub);
    let enroll_sig = device.sign(&enroll);
    let rot_exp: [u8; 32] = pattern(15);
    let rd = rotate_device_message(
        &daemon.key_id(),
        &device.key_id(),
        &new_device.public(),
        &rot_exp,
    );
    let rd_sig = new_device.sign(&rd);
    let rdm = rotate_daemon_message(&daemon.key_id(), &next_daemon.key_id());
    write(
        "proofs.json",
        &json!({
            "about": "Pairing proofs (Phase 6 spec 7.3; `short_proofs`: the short form of 7.6 as amended, inv_id = prefix ‖ 12 zero bytes and secret[0..16]) and the signed statements of 7.4 and 7.7. `message_after_context` is the signed message after `PROTOCOL_CONTEXT ‖ \" \" ‖ suffix` (prepended by the test; it starts with the 0x00 separator). Keys are throw-away P-256 keys (SEC1 hex); signatures are fixed-form r ‖ s.",
            "pair_proofs": [pair(&s32)],
            "short_proofs": [short(&s32)],
            "enroll_ssh": {
                "suffix": context::sig::ENROLL_SSH,
                "nonce": hex(&nonce),
                "daemon_key_id": daemon.key_id().hex(),
                "device": hex(&dev_pub.sec1()),
                "message_after_context": after(&enroll, context::sig::ENROLL_SSH),
                "sig": hex(&enroll_sig),
            },
            "rotate_device": {
                "suffix": context::sig::ROTATE_DEVICE,
                "daemon_key_id": daemon.key_id().hex(),
                "old_key_id": device.key_id().hex(),
                "new": hex(&new_device.public().sec1()),
                "exporter": hex(&rot_exp),
                "message_after_context": after(&rd, context::sig::ROTATE_DEVICE),
                "sig_new": hex(&rd_sig),
            },
            "rotate_daemon": {
                "suffix": context::sig::ROTATE_DAEMON,
                "old": hex(&daemon.public().sec1()),
                "next": hex(&next_daemon.public().sec1()),
                "message_after_context": after(&rdm, context::sig::ROTATE_DAEMON),
                "sig_old": hex(&daemon.sign(&rdm)),
                "sig_next": hex(&next_daemon.sign(&rdm)),
            },
        }),
    );
}

fn wraps() {
    let cases = [
        (
            pattern::<32>(20),
            pattern::<16>(21),
            pattern::<16>(22),
            1u32,
            pattern::<32>(23),
            pattern::<12>(24),
        ),
        ([0u8; 32], [0u8; 16], [0u8; 16], 0, [0u8; 32], [0u8; 12]),
        (
            [0xff; 32],
            [0xff; 16],
            [0xff; 16],
            u32::MAX,
            [0xff; 32],
            [0xff; 12],
        ),
    ];
    let valid: Vec<Value> = cases
        .iter()
        .map(|(j, id, ns, epoch, k, nonce)| {
            let w = crate::join::join_wrap_with_nonce(j, id, ns, *epoch, k, nonce);
            json!({
                "j": hex(j), "aad_id": hex(id), "ns": hex(ns), "epoch": epoch,
                "k_sync": hex(k), "nonce": hex(nonce), "wrap": hex(&w),
            })
        })
        .collect();
    write(
        "join_wraps.json",
        &json!({
            "about": "Join wraps (Phase 6 spec 11.3): wrap = 0x01 ‖ nonce ‖ ChaCha20-Poly1305(HKDF-SHA256(j, salt none, info PROTOCOL_CONTEXT ‖ \" sync join v1\", 32), nonce, ns ‖ epoch (u32 BE) ‖ K_sync, aad PROTOCOL_CONTEXT ‖ \" sync join v1\" ‖ 0x00 ‖ aad_id). Each `wrap` unwraps with `j` and `aad_id` to the listed values; a fixed nonce is used for the fixtures only.",
            "valid": valid,
        }),
    );
}

fn device_json(key: &Identity, name: &str) -> Value {
    json!({
        "key": b64(&key.public().sec1()),
        "key_id": key.key_id().hex(),
        "name": name,
        "platform": "linux",
        "role": "read-write",
        "added_by": "local",
        "added_ms": 1_763_300_000_000u64,
        "expires_ms": null,
        "last_seen_ms": null,
        "install_id": hex(&pattern::<16>(30)),
        "notify_epoch": 1,
        "epoch_started_ms": 1_763_300_000_000u64,
        "push": null,
        "next_key": null,
    })
}

fn registry_files() {
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    let c = Identity::generate().unwrap();
    let mut full_dev = device_json(&b, "phone");
    full_dev["platform"] = json!("android");
    full_dev["role"] = json!("admin");
    full_dev["added_by"] = json!(a.key_id().hex());
    full_dev["expires_ms"] = json!(1_763_400_000_000u64);
    full_dev["last_seen_ms"] = json!(1_763_300_500_000u64);
    full_dev["push"] = json!({ "push_id": hex(&pattern::<16>(31)), "relay_url": "https://relay.example", "enabled": true });
    full_dev["next_key"] = json!(b64(&c.public().sec1()));
    let full = json!({
        "v": 1,
        "devices": [device_json(&a, "laptop"), full_dev],
        "invitations_burned": [{ "id": hex(&pattern::<16>(32)), "at_ms": 1_763_300_000_000u64 }],
        "routing_id": hex(&pattern::<16>(33)),
        "denied_tickets": [{ "tid": hex(&pattern::<16>(34)), "exp_ms": 1_763_400_000_000u64 }],
        "daemon_rotation": { "next_key_id": c.key_id().hex(), "announced_ms": 1_763_300_000_000u64 },
    });
    let empty = json!({
        "v": 1, "devices": [], "invitations_burned": [], "routing_id": null,
        "denied_tickets": [], "daemon_rotation": null,
    });
    write("devices/valid-empty.json", &empty);
    write("devices/valid-full.json", &full);
    let mutate = |f: &dyn Fn(&mut Value)| {
        let mut v = full.clone();
        f(&mut v);
        v
    };
    let bad: Vec<(&str, Value)> = vec![
        ("version-2", mutate(&|v| v["v"] = json!(2))),
        ("unknown-field", mutate(&|v| v["extra"] = json!(1))),
        (
            "unknown-device-field",
            mutate(&|v| v["devices"][0]["extra"] = json!(1)),
        ),
        (
            "missing-devices",
            mutate(&|v| {
                v.as_object_mut().unwrap().remove("devices");
            }),
        ),
        (
            "key-id-mismatch",
            mutate(&|v| v["devices"][0]["key_id"] = json!(b.key_id().hex())),
        ),
        (
            "key-not-on-curve",
            mutate(&|v| {
                let mut p = a.public().sec1();
                p[64] ^= 1;
                v["devices"][0]["key"] = json!(b64(&p));
            }),
        ),
        (
            "key-uppercase-hex-id",
            mutate(&|v| v["devices"][0]["key_id"] = json!(a.key_id().hex().to_uppercase())),
        ),
        (
            "duplicate-device",
            mutate(&|v| {
                let d = v["devices"][0].clone();
                v["devices"].as_array_mut().unwrap().push(d);
            }),
        ),
        (
            "name-bidi",
            mutate(&|v| v["devices"][0]["name"] = json!("lap\u{202e}top")),
        ),
        (
            "name-over-64",
            mutate(&|v| v["devices"][0]["name"] = json!("x".repeat(65))),
        ),
        (
            "platform-unknown",
            mutate(&|v| v["devices"][0]["platform"] = json!("beos")),
        ),
        (
            "role-unknown",
            mutate(&|v| v["devices"][0]["role"] = json!("owner")),
        ),
        (
            "added-by-unknown",
            mutate(&|v| v["devices"][0]["added_by"] = json!("root")),
        ),
        (
            "install-id-short",
            mutate(&|v| v["devices"][0]["install_id"] = json!("00")),
        ),
        (
            "negative-time",
            mutate(&|v| v["devices"][0]["added_ms"] = json!(-1)),
        ),
        (
            "epoch-over-u32",
            mutate(&|v| v["devices"][0]["notify_epoch"] = json!(4_294_967_296u64)),
        ),
        (
            "push-relay-credential",
            mutate(&|v| v["devices"][1]["push"]["relay_url"] = json!("https://k@relay.example")),
        ),
        (
            "next-key-equals-key",
            mutate(&|v| v["devices"][1]["next_key"] = v["devices"][1]["key"].clone()),
        ),
        (
            "routing-id-bad",
            mutate(&|v| v["routing_id"] = json!("xyz")),
        ),
        (
            "denied-ticket-bad",
            mutate(&|v| v["denied_tickets"][0]["tid"] = json!(1)),
        ),
        (
            "too-many-devices",
            mutate(&|v| {
                let mut list = Vec::new();
                for i in 0..65u8 {
                    let k = Identity::generate().unwrap();
                    list.push(device_json(&k, &format!("d{i}")));
                }
                v["devices"] = json!(list);
            }),
        ),
        (
            "burned-without-time",
            mutate(&|v| v["invitations_burned"] = json!([hex(&pattern::<16>(32))])),
        ),
        (
            "too-many-burned",
            mutate(&|v| {
                v["invitations_burned"] = json!(
                    (0..257u32)
                        .map(
                            |i| json!({ "id": format!("{i:032x}"), "at_ms": 1_763_300_000_000u64 })
                        )
                        .collect::<Vec<_>>()
                );
            }),
        ),
    ];
    for (n, v) in &bad {
        write(&format!("devices/invalid-{n}.json"), v);
    }
    std::fs::write(
        dir().join("devices/invalid-truncated.json"),
        &serde_json::to_vec(&full).unwrap()[..100],
    )
    .unwrap();
    std::fs::write(
        dir().join("devices/invalid-not-json.json"),
        b"\x00\xff garbage\n",
    )
    .unwrap();
    std::fs::write(
        dir().join("devices/invalid-trailing.json"),
        format!("{full} {{}}\n"),
    )
    .unwrap();

    let known = json!({
        "v": 1,
        "daemons": [{
            "key": b64(&a.public().sec1()),
            "key_id": a.key_id().hex(),
            "next_key": b64(&c.public().sec1()),
            "name": "build box",
            "endpoints": ["100.64.0.7:7420", "box.lan:7420"],
            "broker": { "url": "https://broker.example/v1", "routing_id": hex(&pattern::<16>(35)) },
            "role": "read-write",
            "notify_epoch": 2,
        }, {
            "key": b64(&b.public().sec1()),
            "key_id": b.key_id().hex(),
            "next_key": null,
            "name": "B\u{fc}ro",
            "endpoints": [],
            "broker": null,
            "role": "read-only",
            "notify_epoch": 1,
        }],
    });
    write("daemons/valid.json", &known);
    write(
        "daemons/valid-empty.json",
        &json!({ "v": 1, "daemons": [] }),
    );
    let km = |f: &dyn Fn(&mut Value)| {
        let mut v = known.clone();
        f(&mut v);
        v
    };
    let kbad: Vec<(&str, Value)> = vec![
        ("version-0", km(&|v| v["v"] = json!(0))),
        (
            "unknown-field",
            km(&|v| v["daemons"][0]["ticket"] = json!("x")),
        ),
        (
            "key-id-mismatch",
            km(&|v| v["daemons"][0]["key_id"] = json!(b.key_id().hex())),
        ),
        (
            "duplicate",
            km(&|v| {
                let d = v["daemons"][0].clone();
                v["daemons"].as_array_mut().unwrap().push(d);
            }),
        ),
        (
            "endpoint-space",
            km(&|v| v["daemons"][0]["endpoints"][0] = json!("a b:1")),
        ),
        (
            "five-endpoints",
            km(&|v| v["daemons"][0]["endpoints"] = json!(["a:1", "b:1", "c:1", "d:1", "e:1"])),
        ),
        (
            "broker-credential",
            km(&|v| v["daemons"][0]["broker"]["url"] = json!("https://k@broker.example")),
        ),
        (
            "role-letters",
            km(&|v| v["daemons"][0]["role"] = json!("rw")),
        ),
        (
            "name-control",
            km(&|v| v["daemons"][0]["name"] = json!("a\u{7}b")),
        ),
    ];
    for (n, v) in &kbad {
        write(&format!("daemons/invalid-{n}.json"), v);
    }
}

#[test]
#[ignore = "writes the committed fixtures; run by hand"]
fn regenerate_fixtures() {
    let daemon = Identity::generate().unwrap();
    uris(&daemon);
    codes();
    proofs();
    wraps();
    registry_files();
}
