//! Golden registry-index fixtures (plugins spec 10.4), shared with the Go
//! registry service in the services repository: it must produce indexes
//! this client accepts and refuse the same hostile ones.
//!
//! `tests/fixtures/index/cases.json` lists each case (index file,
//! signature file, the highest serial the client has seen, the expected
//! outcome). Everything is signed with a **throwaway test key** whose seed
//! is committed beside them (`THROWAWAY-TEST-KEY-DO-NOT-USE.seed`); it
//! protects nothing and must never sign anything real.
//!
//! `fixtures_are_current` checks the committed files are exactly what the
//! generator below produces (minisign signatures are deterministic);
//! after changing the generator, rewrite them with
//! `cargo test -p <this crate> --test golden -- --ignored write_fixtures`.

#[path = "../src/test_support/minisign.rs"]
mod minisign;

use std::collections::BTreeMap;
use std::path::PathBuf;

use hermitty_plugin_registry::index::trusted_comment;
use hermitty_plugin_registry::{RegistryError, RegistryIndex};
use minisign::{TestKey, b64};
use serde_json::{Value, json};

/// The throwaway key's Ed25519 seed: SHA-256 would be nicer, but a literal
/// is easier to reproduce in Go. Never use this key for anything real.
const SEED: [u8; 32] = *b"THROWAWAY-REGISTRY-TEST-KEY-0001";
/// Its minisign key id.
const KEY_ID: [u8; 8] = *b"TESTKEY1";
/// Another throwaway key, for the wrong-key case.
const OTHER_SEED: [u8; 32] = *b"THROWAWAY-REGISTRY-OTHER-KEY-002";

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/index")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn ext() -> &'static str {
    hermitty_brand::PLUGIN_PACKAGE_EXTENSION
}

fn good() -> Value {
    json!({
        "format": 1,
        "serial": 42,
        "generated": 1_790_000_000u64,
        "artifact_hosts": ["cdn.registry.example"],
        "plugins": [
            {
                "id": "dev.example.hello",
                "name": "Hello",
                "description": "Says hello.\nTwo lines.",
                "publisher": "Example Publisher",
                "releases": [
                    {
                        "version": "1.0.0",
                        "api": "1.0.0-draft.1",
                        "kind": "component",
                        "capabilities": ["ui.notify"],
                        "url": format!("artifacts/dev.example.hello/1.0.0.{}", ext()),
                        "size": 73825,
                        "sha256": "0".repeat(63) + "1",
                        "yanked": true
                    },
                    {
                        "version": "1.1.0",
                        "api": "1.0.0-draft.1",
                        "kind": "component",
                        "capabilities": ["ui.notify", "ui.status", "net:https://api.example.com/*"],
                        "url": format!("https://cdn.registry.example/hello/1.1.0.{}", ext()),
                        "size": 74001,
                        "sha256": "ab".repeat(32),
                        "key": TestKey::from_seed(*b"THROWAWAY-PUBLISHER-TEST-KEY-003", *b"PUBKEY01").public()
                    }
                ]
            },
            {
                "id": "dev.example.ssh-tools",
                "name": "SSH Tools",
                "description": "",
                "publisher": "",
                "releases": [
                    {
                        "version": "0.2.0-beta.1",
                        "api": "1.0",
                        "kind": "service",
                        "capabilities": ["process.spawn:ssh", "fs.read:~/.ssh/config"],
                        "url": format!("artifacts/dev.example.ssh-tools/0.2.0-beta.1.{}", ext()),
                        "size": 1048576,
                        "sha256": "cd".repeat(32)
                    }
                ]
            }
        ]
    })
}

fn set(mut v: Value, path: &[&str], new: Value) -> Value {
    let mut at = &mut v;
    for p in &path[..path.len() - 1] {
        at = match p.parse::<usize>() {
            Ok(i) => &mut at[i],
            Err(_) => &mut at[*p],
        };
    }
    let last = path[path.len() - 1];
    match last.parse::<usize>() {
        Ok(i) => at[i] = new,
        Err(_) => at[last] = new,
    }
    v
}

struct Case {
    name: &'static str,
    index: Vec<u8>,
    signature: String,
    seen: u64,
    expect: &'static str,
    note: &'static str,
}

fn pretty(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec_pretty(v).unwrap();
    b.push(b'\n');
    b
}

fn cases() -> Vec<Case> {
    let key = TestKey::from_seed(SEED, KEY_ID);
    let other = TestKey::from_seed(OTHER_SEED, *b"OTHERKEY");
    let signed = |v: &Value| {
        let b = pretty(v);
        let serial = v["serial"].as_u64().unwrap_or(0);
        let s = key.sign(&b, &trusted_comment(serial));
        (b, s)
    };
    let mut out = Vec::new();
    let mut push = |name, (index, signature): (Vec<u8>, String), seen, expect, note| {
        out.push(Case {
            name,
            index,
            signature,
            seen,
            expect,
            note,
        })
    };
    let g = good();
    push("good", signed(&g), 0, "ok", "a valid index");
    push(
        "good-same-serial",
        signed(&g),
        42,
        "ok",
        "the serial already seen is accepted again",
    );
    push(
        "rollback",
        signed(&g),
        43,
        "rollback",
        "serial lower than the highest seen",
    );
    push(
        "empty",
        signed(&json!({"format": 1, "serial": 1, "generated": 0, "plugins": []})),
        0,
        "ok",
        "no plugins, no artifact_hosts",
    );
    {
        let (mut b, s) = signed(&g);
        let i = b.iter().position(|c| *c == b'H').unwrap();
        b[i] = b'J';
        push(
            "tampered",
            (b, s),
            0,
            "signature",
            "one byte changed after signing",
        );
    }
    {
        let b = pretty(&g);
        let s = other.sign(&b, &trusted_comment(42));
        push("wrong-key", (b, s), 0, "signature", "signed by another key");
    }
    {
        let b = pretty(&g);
        let s = key.sign(&b, &trusted_comment(41));
        push(
            "wrong-comment-serial",
            (b.clone(), s),
            0,
            "statement",
            "trusted comment names another serial",
        );
        let s = key.sign(
            &b,
            &format!(
                "{} id=dev.example.hello version=1.1.0",
                hermitty_brand::PLUGIN_SIGNATURE_CONTEXT
            ),
        );
        push(
            "wrong-comment-purpose",
            (pretty(&g), s),
            0,
            "statement",
            "a plugin statement, not an index",
        );
    }
    let bad: &[(&'static str, Value, &'static str)] = &[
        (
            "format-2",
            set(g.clone(), &["format"], json!(2)),
            "unknown format version",
        ),
        (
            "unknown-field",
            set(g.clone(), &["mirror"], json!("x")),
            "unknown top-level field",
        ),
        (
            "unknown-release-field",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "signature"],
                json!("x"),
            ),
            "unknown release field",
        ),
        (
            "bad-id",
            set(g.clone(), &["plugins", "0", "id"], json!("Hello")),
            "not a reverse-DNS id",
        ),
        (
            "duplicate-plugin",
            set(
                g.clone(),
                &["plugins", "1", "id"],
                json!("dev.example.hello"),
            ),
            "two entries with one id",
        ),
        (
            "duplicate-version",
            set(
                g.clone(),
                &["plugins", "0", "releases", "1", "version"],
                json!("1.0.0"),
            ),
            "two releases with one version",
        ),
        (
            "bad-version",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "version"],
                json!("1.0"),
            ),
            "not semver",
        ),
        (
            "bad-api",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "api"],
                json!("1.0.0"),
            ),
            "a released API written as a full version",
        ),
        (
            "bad-capability",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "capabilities", "0"],
                json!("root"),
            ),
            "unknown capability",
        ),
        (
            "bad-sha256",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "sha256"],
                json!("AB".repeat(32)),
            ),
            "upper-case hex",
        ),
        (
            "zero-size",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "size"],
                json!(0),
            ),
            "size 0",
        ),
        (
            "oversize",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "size"],
                json!(67_108_865u64),
            ),
            "larger than the 64 MiB archive limit",
        ),
        (
            "http-url",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "url"],
                json!("http://cdn.registry.example/x"),
            ),
            "plain http artefact URL",
        ),
        (
            "traversal-url",
            set(
                g.clone(),
                &["plugins", "0", "releases", "0", "url"],
                json!("artifacts/../../etc/passwd"),
            ),
            "dot-dot in a relative URL",
        ),
        (
            "userinfo-url",
            set(
                g.clone(),
                &["plugins", "0", "releases", "1", "url"],
                json!("https://user@cdn.registry.example/x"),
            ),
            "user information in a URL",
        ),
        (
            "bad-key",
            set(
                g.clone(),
                &["plugins", "0", "releases", "1", "key"],
                json!("RWnotakey"),
            ),
            "not a minisign public key",
        ),
        (
            "bidi-name",
            set(g.clone(), &["plugins", "0", "name"], json!("Hel\u{202e}lo")),
            "bidirectional override in a display string",
        ),
        (
            "control-publisher",
            set(
                g.clone(),
                &["plugins", "0", "publisher"],
                json!("Ex\u{0007}ample"),
            ),
            "control character in a display string",
        ),
        (
            "no-releases",
            set(g.clone(), &["plugins", "1", "releases"], json!([])),
            "a plugin without releases",
        ),
        (
            "bad-artifact-host",
            set(
                g.clone(),
                &["artifact_hosts", "0"],
                json!("CDN.registry.example"),
            ),
            "artifact_hosts entries are lower-case host[:port]",
        ),
        (
            "negative-serial",
            set(g.clone(), &["serial"], json!(-1)),
            "serial is an unsigned integer",
        ),
    ];
    for (name, v, note) in bad {
        // Signed correctly: the content itself must be refused. Signed with
        // the serial the file claims (0 when it is not a number).
        push(name, signed(v), 0, "format", note);
    }
    out
}

fn manifest_json(cases: &[Case]) -> Vec<u8> {
    let list: Vec<Value> = cases
        .iter()
        .map(|c| {
            json!({
                "name": c.name,
                "index": format!("{}.index.json", c.name),
                "signature": format!("{}.index.json.minisig", c.name),
                "seen_serial": c.seen,
                "expect": c.expect,
                "note": c.note,
            })
        })
        .collect();
    let key = TestKey::from_seed(SEED, KEY_ID);
    pretty(&json!({
        "about": "Golden registry index fixtures (docs/specs/plugins.md 10.4). Signed with a THROWAWAY TEST KEY whose seed is committed here: it protects nothing and must never sign anything real. expect: ok | signature (does not verify with the key) | statement (verifies, but the trusted comment is not `<dir>-registry-index-v1 serial=<serial>` for the file's serial) | rollback (serial lower than seen_serial) | format (verifies, content refused).",
        "public_key": key.public(),
        "public_key_file": "THROWAWAY-TEST-KEY.pub",
        "secret_seed_file": "THROWAWAY-TEST-KEY-DO-NOT-USE.seed",
        "trusted_comment": trusted_comment(0).replace("serial=0", "serial=<serial>"),
        "cases": list,
    }))
}

fn files() -> BTreeMap<String, Vec<u8>> {
    let cases = cases();
    let key = TestKey::from_seed(SEED, KEY_ID);
    let mut f = BTreeMap::new();
    f.insert("cases.json".to_owned(), manifest_json(&cases));
    f.insert(
        "THROWAWAY-TEST-KEY.pub".to_owned(),
        format!(
            "untrusted comment: THROWAWAY TEST KEY (registry fixtures only) {}\n{}\n",
            hex(&KEY_ID).to_uppercase(),
            key.public()
        )
        .into_bytes(),
    );
    f.insert(
        "THROWAWAY-TEST-KEY-DO-NOT-USE.seed".to_owned(),
        format!(
            "# THROWAWAY TEST KEY for the registry fixtures. Never sign anything real with it.\n# Ed25519 seed (hex) and minisign key id (hex):\nseed={}\nkey_id={}\n# base64 of the same seed: {}\n",
            hex(&SEED),
            hex(&KEY_ID),
            b64(&SEED)
        )
        .into_bytes(),
    );
    for c in cases {
        f.insert(format!("{}.index.json", c.name), c.index);
        f.insert(
            format!("{}.index.json.minisig", c.name),
            c.signature.into_bytes(),
        );
    }
    f
}

#[test]
#[ignore = "rewrites the committed fixtures"]
fn write_fixtures() {
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    for (name, bytes) in files() {
        std::fs::write(d.join(name), bytes).unwrap();
    }
}

#[test]
fn fixtures_are_current() {
    let d = dir();
    for (name, bytes) in files() {
        let on_disk = std::fs::read(d.join(&name)).unwrap_or_default();
        assert!(
            on_disk == bytes,
            "{name} differs from the generator; run the ignored write_fixtures test"
        );
    }
}

#[test]
fn golden_cases() {
    let d = dir();
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(d.join("cases.json")).unwrap()).unwrap();
    let key = manifest["public_key"].as_str().unwrap();
    let pub_file = std::fs::read_to_string(d.join("THROWAWAY-TEST-KEY.pub")).unwrap();
    assert_eq!(pub_file.lines().nth(1), Some(key));
    let cases = manifest["cases"].as_array().unwrap();
    assert!(cases.len() >= 25);
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let index = std::fs::read(d.join(c["index"].as_str().unwrap())).unwrap();
        let sig = std::fs::read_to_string(d.join(c["signature"].as_str().unwrap())).unwrap();
        let seen = c["seen_serial"].as_u64().unwrap();
        let got = RegistryIndex::verify(&index, &sig, key, seen);
        let class = match &got {
            Ok(_) => "ok",
            Err(RegistryError::Verify(
                hermitty_plugin_package::signature::VerifyError::NoStatement,
            )) => "statement",
            Err(RegistryError::Verify(_)) => "signature",
            Err(RegistryError::Rollback { .. }) => "rollback",
            Err(RegistryError::Format(_)) => "format",
            Err(e) => panic!("{name}: unexpected {e}"),
        };
        assert_eq!(class, c["expect"].as_str().unwrap(), "{name}: {got:?}");
    }
}
