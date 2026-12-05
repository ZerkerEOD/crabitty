//! Property tests over arbitrary input: the config file is untrusted, so
//! no input may panic, and every accepted input must resolve to a
//! configuration that passes [`validate`](crate::validate). Deterministic
//! (fixed seeds) so a failure reproduces.

use crate::load::{Sink, parse_bytes};
use crate::{Layer, Sources, load, validate};

/// xorshift64*: small, deterministic, good enough for input generation.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        let mut x = self.0 | 1;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const EXAMPLE: &str = include_str!("../example-config.toml");

/// Fragments that steer random documents towards interesting parser and
/// validator paths.
const TOKENS: &[&str] = &[
    "[font]",
    "[colors]",
    "[[font]]",
    "[shell.env]",
    "[keybinds]",
    "font.size",
    "size",
    "=",
    " ",
    "\n",
    "\r\n",
    "\"",
    "'''",
    "\"\"\"",
    "#",
    "[",
    "]",
    "{",
    "}",
    ",",
    ".",
    "1",
    "-1",
    "1e400",
    "nan",
    "inf",
    "0x7fffffffffffffff",
    "99999999999999999999",
    "true",
    "1979-05-27T00:00:00Z",
    "\"#zzzzzz\"",
    "\"#ffffff\"",
    "\"block\"",
    "\\u0000",
    "é",
    "\u{feff}",
    "version",
    "2",
    "palette",
    "keybinds",
    "\"ctrl+c\"",
    "\"copy\"",
    "env",
    "A=B",
    "\0",
    // Phase 5 tables.
    "[[notify.rule]]",
    "[[notify.channel]]",
    "[notify.channel.options]",
    "[session.host.\"prod\"]",
    "[client.prefix_keys]",
    "[client.caps]",
    "[sessiond.limits]",
    "[relay]",
    "when.any",
    "remote_command",
    "\"15s\"",
    "\"4MiB\"",
    "\"auto\"",
    "\"detach\"",
    "interval",
    "deadline",
    // Phase 6 tables.
    "[sessiond.listen]",
    "[broker]",
    "[services]",
    "[sync]",
    "address",
    "allow_public_bind",
    "accept_managed",
    "sync",
    "tunnel",
    "\"i-understand\"",
    "\"127.0.0.1:7443\"",
    "\"[::1]:0\"",
    "\"https://sync.example/x\"",
    "\"https://TESTKEY-1@h\"",
    "\"10m\"",
    // Programs that control a session.
    "[sessiond.control]",
    "default_rights",
    "\"write\"",
    "\"read_screen\"",
    // The status bar, its commands, the overview and the right-click rule.
    "[status_bar]",
    "[status_bar.format]",
    "[[status_bar.command]]",
    "[sessiond.status_command.w]",
    "[overview]",
    "right_click",
    "left",
    "argv",
    "on",
    "shell",
    "\"session\"",
    "\"disk:/\"",
    "\"cmd:w\"",
    "\"text:x\"",
    "\"plugin:com.example.tool\"",
    "\"%H:%M\"",
    "\"{percent}\"",
];

fn check_bytes(bytes: &[u8]) {
    let mut diags = Vec::new();
    let mut sink = Sink::new(Layer::User, None, &mut diags);
    let table = parse_bytes(bytes, &mut sink);
    if table.is_some() {
        assert!(diags.iter().all(|d| d.severity != crate::Severity::Error));
        // What the validator passes must deserialize and validate.
        if let Ok(text) = std::str::from_utf8(bytes)
            && let Ok(l) = crate::parse_str(text, Layer::User)
        {
            assert_eq!(validate(&l.config), Ok(()), "{text:?}");
        }
    } else {
        assert!(
            diags.iter().any(|d| d.severity == crate::Severity::Error),
            "rejected without an error: {:?}",
            String::from_utf8_lossy(bytes)
        );
    }
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng(0x00c0_ffee);
    for _ in 0..20_000 {
        let len = rng.below(200);
        let bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        check_bytes(&bytes);
    }
}

#[test]
fn random_token_soup_never_panics() {
    let mut rng = Rng(0xfeed_beef);
    for _ in 0..20_000 {
        let mut s = String::new();
        for _ in 0..rng.below(40) {
            s.push_str(TOKENS[rng.below(TOKENS.len())]);
        }
        check_bytes(s.as_bytes());
    }
}

#[test]
fn mutated_example_never_panics() {
    let mut rng = Rng(0x1234_5678);
    let base = EXAMPLE.as_bytes();
    for _ in 0..3_000 {
        let mut b = base.to_vec();
        for _ in 0..1 + rng.below(8) {
            let i = rng.below(b.len());
            match rng.below(4) {
                0 => b[i] = rng.next() as u8,
                1 => {
                    b.remove(i);
                }
                2 => b.insert(i, TOKENS[rng.below(TOKENS.len())].as_bytes()[0]),
                _ => b.truncate(i),
            }
            if b.is_empty() {
                break;
            }
        }
        check_bytes(&b);
    }
}

#[test]
fn hostile_shapes_never_panic() {
    let deep_array = format!("x = {}{}", "[".repeat(100_000), "]".repeat(100_000));
    let deep_table = format!("x = {}", "{a = ".repeat(50_000));
    let deep_keys = format!("{} = 1", vec!["a"; 50_000].join("."));
    let long_key = format!("{} = 1", "k".repeat(500_000));
    let many_keys: String = (0..30_000).map(|i| format!("k{i} = {i}\n")).collect();
    let long_line = format!("font.family = [{}]", vec!["\"x\""; 100_000].join(","));
    let long_chord = format!("keybinds = {{ \"{}\" = \"copy\" }}", "a".repeat(10_000));
    // Inside the raw arrays of `[notify]` (kept as TOML, Phase 5).
    let rule_deep_array = format!(
        "[[notify.rule]]\nx = {}{}",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    let rule_deep_keys = format!("[[notify.rule]]\n{} = 1", vec!["a"; 50_000].join("."));
    let rule_many: String = (0..20_000)
        .map(|i| format!("[[notify.rule]]\nk = {i}\n"))
        .collect();
    let hosts: String = (0..20_000)
        .map(|i| format!("[session.host.h{i}]\n"))
        .collect();
    for text in [
        deep_array,
        deep_table,
        deep_keys,
        long_key,
        many_keys,
        long_line,
        long_chord,
        rule_deep_array,
        rule_deep_keys,
        rule_many,
        hosts,
    ] {
        check_bytes(text.as_bytes());
    }
    // Over the cap: rejected before parsing.
    let huge = "#".repeat(2 << 20);
    check_bytes(huge.as_bytes());
}

#[test]
fn random_overrides_never_panic() {
    let mut rng = Rng(0xabcd);
    for _ in 0..5_000 {
        let mut s = String::new();
        for _ in 0..rng.below(12) {
            s.push_str(TOKENS[rng.below(TOKENS.len())]);
        }
        let sources = Sources {
            system: None,
            user: None,
            overrides: vec![s],
            prefers_dark: None,
        };
        if let Ok(l) = load(&sources) {
            assert_eq!(validate(&l.config), Ok(()));
        }
    }
}
