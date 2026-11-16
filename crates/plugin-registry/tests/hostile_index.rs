//! Hostile registry indexes (plugins spec 14.2: the registry index parser
//! is fuzzed): a deterministic mutation run over the golden index on
//! stable Rust, in the style of plugin-api's hostile-manifest test. Every
//! input must be accepted or refused without a panic; an accepted index
//! must survive a serialisation round trip and answer search, resolve and
//! update queries. Signatures over mutated bytes and mutated signature
//! files are checked the same way.

use hermitty_plugin_api::PluginId;
use hermitty_plugin_registry::RegistryIndex;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/index")
            .join(name),
    )
    .unwrap()
}

/// xorshift64*, so the run is the same everywhere and needs no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const TOKENS: &[&[u8]] = &[
    b"{",
    b"}",
    b"[",
    b"]",
    b"\"",
    b"\\",
    b":",
    b",",
    b"null",
    b"true",
    b"-1",
    b"1e309",
    b"18446744073709551616",
    b"0.5",
    b"\\u0000",
    b"\\ud800",
    b"\x00",
    b"\xff",
    "\u{202e}".as_bytes(),
    b"\"format\": 2",
    b"\"serial\": 0",
    b"\"yanked\": true",
    b"\"key\": \"RW\"",
    b"\"url\": \"../x\"",
    b"\"url\": \"http://a/b\"",
    b"\"capabilities\": [\"pty.write:any\"]",
    b"\"api\": \"9.9\"",
    b"\"version\": \"1.0.0-a\"",
    b"\"artifact_hosts\": [\"a.example:1\"]",
    b"dev.example.",
];

fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut v = seed.to_vec();
    for _ in 0..=rng.below(8) {
        let at = rng.below(v.len() + 1);
        match rng.below(5) {
            0 if !v.is_empty() => {
                let end = (at + rng.below(48)).min(v.len());
                v.drain(at.min(end)..end);
            }
            1 => {
                let t = TOKENS[rng.below(TOKENS.len())];
                for _ in 0..=rng.below(4) {
                    v.splice(at..at, t.iter().copied());
                }
            }
            2 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] = rng.next() as u8;
            }
            3 => {
                let start = rng.below(v.len() + 1);
                let end = (start + rng.below(512)).min(v.len());
                let copy = v[start..end].to_vec();
                v.splice(at..at, copy);
            }
            _ => {
                let t = TOKENS[rng.below(TOKENS.len())];
                v.splice(at..at, t.iter().copied());
            }
        }
    }
    v
}

fn check(bytes: &[u8]) -> bool {
    let Ok(idx) = RegistryIndex::parse(bytes, 0) else {
        return false;
    };
    let again = serde_json::to_vec(&idx).expect("serialises");
    assert_eq!(RegistryIndex::parse(&again, 0).expect("round trip"), idx);
    let host = hermitty_plugin_api::version::host_api();
    let _ = idx.search("a b");
    for p in &idx.plugins {
        let _ = idx.resolve(&p.id, None, &host);
        let id = PluginId::parse(&p.id).expect("ids were checked");
        for r in &p.releases {
            let _ = idx.updates([(&id, &r.semver())], &host);
            let _ = r.sha256_bytes();
            let _ = r.api_range().expect("api was checked");
        }
    }
    true
}

#[test]
fn mutations_never_panic() {
    let seeds = [fixture("good.index.json"), fixture("empty.index.json")];
    let mut rng = Rng(0x1d3a_5eed_0000_0001);
    let mut accepted = 0;
    for i in 0..20_000 {
        let input = mutate(&mut rng, &seeds[i % seeds.len()]);
        if check(&input) {
            accepted += 1;
        }
    }
    eprintln!("hostile index: {accepted} of 20000 mutated indexes accepted");
    // The run must reach the accepting path as well as rejections.
    assert!(accepted > 50, "only {accepted} mutated indexes parsed");
}

#[test]
fn mutated_signatures_never_panic_and_never_verify() {
    let index = fixture("good.index.json");
    let sig = fixture("good.index.json.minisig");
    let manifest: serde_json::Value = serde_json::from_slice(&fixture("cases.json")).unwrap();
    let key = manifest["public_key"].as_str().unwrap();
    assert!(RegistryIndex::verify(&index, std::str::from_utf8(&sig).unwrap(), key, 0).is_ok());
    let mut rng = Rng(0xfeed_beef_0bad_c0de);
    for i in 0..5_000 {
        let s = mutate(&mut rng, &sig);
        let Ok(s) = std::str::from_utf8(&s) else {
            continue;
        };
        if s == std::str::from_utf8(&sig).unwrap() {
            continue;
        }
        // Mutating the signature file may only leave the outcome "ok" if
        // the mutation touched what the format ignores (the untrusted
        // comment, trailing whitespace, anything after the fourth line);
        // the signature lines and the trusted comment must match exactly.
        if RegistryIndex::verify(&index, s, key, 0).is_ok() {
            let signed = |t: &str| {
                t.lines()
                    .skip(1)
                    .take(3)
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            assert_eq!(
                signed(s),
                signed(std::str::from_utf8(&sig).unwrap()),
                "mutation {i} verified with changed signed content"
            );
        }
        // Mutated index bytes under the honest signature never verify.
        let m = mutate(&mut rng, &index);
        if m != index {
            assert!(RegistryIndex::verify(&m, std::str::from_utf8(&sig).unwrap(), key, 0).is_err());
        }
    }
}

#[test]
fn pathological_inputs() {
    let deep = "[".repeat(100_000);
    let deep_obj = "{\"a\":".repeat(50_000);
    let long = format!(
        "{{\"format\":1,\"serial\":1,\"generated\":1,\"plugins\":[{{\"id\":\"dev.example.x\",\"name\":\"{}\",\"releases\":[]}}]}}",
        "a".repeat(1 << 20)
    );
    let many = format!(
        "{{\"format\":1,\"serial\":1,\"generated\":1,\"plugins\":[{}]}}",
        vec!["{\"id\":\"dev.example.x\",\"name\":\"x\",\"releases\":[]}"; 20_000].join(",")
    );
    let huge_number =
        "{\"format\":1,\"serial\":1e999999,\"generated\":1,\"plugins\":[]}".to_owned();
    let too_big = vec![b' '; hermitty_plugin_registry::MAX_INDEX_BYTES + 1];
    for input in [
        deep.into_bytes(),
        deep_obj.into_bytes(),
        long.into_bytes(),
        many.into_bytes(),
        huge_number.into_bytes(),
        too_big,
        Vec::new(),
        b"\xef\xbb\xbf{}".to_vec(),
        b"null".to_vec(),
    ] {
        assert!(!check(&input));
    }
}
