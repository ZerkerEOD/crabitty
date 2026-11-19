//! Hostile manifests (owner spec 11: "fuzz plugin manifests"; plugins spec
//! 11.2): a deterministic mutation run over seed manifests on stable Rust.
//! Every input must be accepted or rejected without a panic, and an
//! accepted manifest must survive an index round trip. The coverage-guided
//! fuzz target (cargo-fuzz, nightly) is added by the manifest work package
//! and replays its corpus through the same `check` function.

use crabitty_plugin_api::Manifest;
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};

const SEEDS: &[&str] = &[
    r#"
manifest = 1
id = "dev.example.hello"
name = "Hello"
version = "1.0.0"
api = "1.0.0-draft.1"
kind = "component"
activation = ["onCommand:greet", "onStartupFinished"]
capabilities = ["ui.notify", "net:https://example.com/*"]
depends = { "dev.example.base" = "^1.2" }
load_after = ["dev.example.theme"]

[entry]
component = "hello.wasm"

[[actions]]
name = "greet"
title = "Say Hello"
argument = "optional"
keys = ["ctrl+alt+h"]

[[menus]]
location = "context"
action = "greet:x"
title = "Greet"

[[status]]
id = "count"
title = "Greetings"

[[settings]]
key = "who"
type = "string"
default = "\"world\""
title = "Who"
"#,
    r#"
manifest = 1
id = "dev.example.ssh-manager"
name = "SSH"
version = "0.1.0-beta.2"
api = "1.0"
kind = "service"
priority = "idle"
activation = ["onView:hosts", "onUri:ssh"]
capabilities = ["fs.read:~/.ssh/config", "process.spawn:ssh,ssh-keygen", "agent.sock", "pane.open:ssh", "profiles"]

[entry]
linux = "bin/ssh-manager"
windows = "bin/ssh-manager.exe"

[[panels]]
id = "hosts"
title = "Hosts"
"#,
];

/// A manifest using every API 1.1 declaration (remote-sessions spec 16).
/// Mutated in a run of its own, so the 1.0 run's accept vector stays
/// comparable with the Go service's port.
const SEED_1_1: &str = r#"
manifest = 1
id = "dev.example.agents"
name = "Agents"
version = "0.1.0"
api = "1.0.0-draft.1"
kind = "service"
hosts = ["daemon", "gui"]
activation = ["onHook:claude", "onChannel:agents", "onSession", "onEvent:plugin:dev.example.agents/*", "onNotifyKind:ntfy"]
capabilities = ["terminal.processes", "events.emit", "events.read:plugin:dev.example.agents/*,command.*", "net.connect:smtp.example.com:587,[2001:db8::1]:465"]

[entry]
linux = "bin/agents"

[[hook]]
name = "claude"
timeout_s = 600

[[channel]]
name = "agents"
readonly = "observe"

[[channel]]
name = "agents"
plugin = "dev.example.agents"

[[channel_kind]]
id = "ntfy"
title = "ntfy"

[[channel_kind.options]]
key = "priority"
type = "choice"
title = "Priority"
choices = ["low", "high"]
"#;

/// Tokens aimed at the API 1.1 fields.
const TOKENS_1_1: &[&[u8]] = &[
    b"hosts = []",
    b"\"daemon\"",
    b"\"gui\"",
    b"\"Daemon\"",
    b"[[hook]]",
    b"[[channel]]",
    b"[[channel_kind]]",
    b"[[channel_kind.options]]",
    b"timeout_s = 4294967296",
    b"onHook:",
    b"onEvent:*",
    b"net.connect:",
    b":65536",
    b"[::",
    b"plugin = ",
    b"readonly = ",
];

/// A small deterministic generator (xorshift64*), so the run is the same
/// on every machine and needs no dependency.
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
    b"[",
    b"]",
    b"{",
    b"}",
    b"\"",
    b"'",
    b"\\",
    b"=",
    b"\n",
    b"#",
    b".",
    b",",
    b":",
    b"..",
    b"\x00",
    b"\xff",
    "\u{202e}".as_bytes(),
    b"[[actions]]",
    b"manifest = 2",
    b"-1",
    b"1e309",
    b"onCommand:",
    b"pty.write:any",
    b"../",
    b"C:\\",
    b"\"\"\"",
    b"inf",
    b"nan",
];

fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut v = seed.to_vec();
    for _ in 0..=rng.below(8) {
        let at = rng.below(v.len() + 1);
        match rng.below(5) {
            0 if !v.is_empty() => {
                let end = (at + rng.below(32)).min(v.len());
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
                // Duplicate a slice (repeated keys, long strings).
                let start = rng.below(v.len() + 1);
                let end = (start + rng.below(256)).min(v.len());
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

fn check(bytes: &[u8]) {
    if let Ok(m) = Manifest::parse(bytes) {
        let idx = ManifestIndex {
            api_version: "x".into(),
            entries: vec![IndexEntry {
                manifest: m,
                trust: crabitty_plugin_api::TrustLevel::Unsigned,
                enabled: true,
                dir: "/p".into(),
                manifest_stamp: FileStamp::default(),
                entry_sha256: [0; 32],
                palette: vec![],
                profiles: vec![],
            }],
        };
        let bytes = idx.encode().expect("encodes");
        assert_eq!(ManifestIndex::decode(&bytes).expect("decodes"), idx);
    }
}

#[test]
fn seeds_parse() {
    for s in SEEDS.iter().chain([&SEED_1_1]) {
        Manifest::parse(s.as_bytes()).unwrap();
    }
}

/// The API 1.1 fields under 20 000 mutations: never a panic, and an
/// accepted manifest survives the index round trip.
#[test]
fn api_1_1_mutations_never_panic() {
    let mut rng = Rng(0x0001_1000_dead_beef);
    let mut accepted = 0;
    for i in 0..20_000 {
        // Half the inputs get the general mutations, half one API 1.1 token
        // or one changed byte (the seed's declarations depend on each
        // other, so few heavily mutated inputs parse).
        let input = if i % 2 == 0 {
            mutate(&mut rng, SEED_1_1.as_bytes())
        } else {
            let mut v = SEED_1_1.as_bytes().to_vec();
            let at = rng.below(v.len() + 1);
            if rng.below(2) == 0 {
                let t = TOKENS_1_1[rng.below(TOKENS_1_1.len())];
                v.splice(at..at, t.iter().copied());
            } else if at < v.len() {
                v[at] = rng.next() as u8;
            }
            v
        };
        if let Ok(m) = Manifest::parse(&input) {
            accepted += 1;
            assert!(!m.hosts.is_empty() && m.hosts.len() <= 2);
            assert!(m.hooks.iter().all(|h| (1..=600).contains(&h.timeout_s)));
        }
        check(&input);
    }
    assert!(accepted > 100, "only {accepted} mutated manifests parsed");
}

#[test]
fn mutations_never_panic() {
    use sha2::Digest as _;
    let mut rng = Rng(0x5eed_1234_abcd_ef01);
    let mut accepted = 0;
    // One byte per input, 1 accepted / 0 refused, as the Go service's port
    // of this run hashes it (`internal/plugin/corpus_test.go`), so the two
    // parsers' verdicts can be compared input by input.
    let mut vector = sha2::Sha256::new();
    for i in 0..20_000 {
        let seed = SEEDS[i % SEEDS.len()].as_bytes();
        let input = mutate(&mut rng, seed);
        let ok = Manifest::parse(&input).is_ok();
        if ok {
            accepted += 1;
        }
        vector.update([u8::from(ok)]);
        check(&input);
    }
    let digest: String = vector
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    println!(
        "hostile manifests: 20000 mutations, {accepted} accepted, accept-vector sha256 {digest}"
    );
    // The run must exercise the accepting path as well as rejections.
    assert!(accepted > 100, "only {accepted} mutated manifests parsed");
}

#[test]
fn pathological_inputs() {
    let long_string = format!("name = \"{}\"", "a".repeat(60_000));
    let many_keys = "a = 1\n".repeat(10_000);
    let deep_inline = format!("x = {}", "{ a = ".repeat(5_000));
    for input in [
        long_string,
        many_keys,
        deep_inline,
        String::new(),
        "\u{feff}".into(),
    ] {
        check(input.as_bytes());
    }
}
