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

// ------------------------------------------------------------ fill-in

/// The reference the fill-in properties use: the shipped example run
/// through [`commented_out`](crate::edit::commented_out), as close to the
/// real one (which the core crate builds, with each system's key list) as
/// this crate can make.
fn fill_in_reference() -> String {
    crate::edit::commented_out(EXAMPLE)
}

/// The fill-in properties: filling in twice is filling in once; every byte
/// of the file is still there, in order; the file loads to the same
/// configuration with the same warnings (or is refused with the same
/// errors) before and after.
fn check_fill_in(text: &str, reference: &str) {
    let once = crate::edit::fill_in(text, reference);
    assert_eq!(
        crate::edit::fill_in(&once, reference),
        once,
        "a second fill-in changed {text:?}"
    );
    let mut rest = once.bytes();
    assert!(
        text.bytes().all(|b| rest.any(|c| c == b)),
        "a byte of {text:?} is gone"
    );
    assert!(
        crate::edit::loads_alike(text, &once),
        "{text:?} loads differently once filled in"
    );
}

/// Broken, this shows fill-in panicking on, changing the meaning of, or
/// losing bytes of a file of random TOML fragments.
#[test]
fn fill_in_keeps_random_token_soup() {
    let reference = fill_in_reference();
    let mut rng = Rng(0x0f11_1e0f);
    for _ in 0..500 {
        let mut s = String::new();
        for _ in 0..rng.below(30) {
            s.push_str(TOKENS[rng.below(TOKENS.len())]);
        }
        check_fill_in(&s, &reference);
    }
}

/// Broken, this shows fill-in going wrong on a damaged copy of a full
/// config file.
#[test]
fn fill_in_keeps_a_mutated_example() {
    let reference = fill_in_reference();
    let mut rng = Rng(0x00f1_11ed);
    for _ in 0..60 {
        let mut b = EXAMPLE.as_bytes().to_vec();
        for _ in 0..1 + rng.below(6) {
            let i = rng.below(b.len());
            match rng.below(3) {
                0 => b[i] = b"#[]=\"\n "[rng.below(7)],
                1 => {
                    b.remove(i);
                }
                _ => b.insert(i, TOKENS[rng.below(TOKENS.len())].as_bytes()[0]),
            }
        }
        if let Ok(text) = std::str::from_utf8(&b) {
            check_fill_in(text, &reference);
        }
    }
}

/// The example's tables, each with its real key lines: the keys before
/// the first table under `None`.
fn example_sections() -> Vec<(Option<&'static str>, Vec<&'static str>)> {
    let mut out: Vec<(Option<&str>, Vec<&str>)> = vec![(None, Vec::new())];
    for line in EXAMPLE.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with('[') {
            out.push((Some(line), Vec::new()));
        } else if let Some((_, lines)) = out.last_mut() {
            lines.push(line);
        }
    }
    out
}

/// Broken, this shows fill-in refusing (by its last check) a file a
/// person could have written: a part of the example's tables and keys,
/// some keys kept as comments, comments of their own, a header left
/// commented, other line endings, no final newline or a byte order mark.
/// Such a file must be filled in by construction, never left as it is
/// because the result would load differently.
#[test]
fn fill_in_fills_files_people_write() {
    let reference = fill_in_reference();
    let sections = example_sections();
    let mut rng = Rng(0x5e77_1495);
    for _ in 0..200 {
        let mut lines: Vec<String> = Vec::new();
        for (header, keys) in &sections {
            if rng.below(2) == 0 {
                continue;
            }
            if rng.below(8) == 0 {
                lines.push("# my own note".into());
            }
            if let Some(h) = header {
                if rng.below(10) == 0 {
                    lines.push(format!("# {h}"));
                    continue;
                }
                lines.push((*h).to_owned());
            }
            for k in keys {
                match rng.below(5) {
                    0 | 1 => {}
                    2 => lines.push(format!("# {k}")),
                    _ => lines.push((*k).to_owned()),
                }
            }
            if rng.below(3) == 0 {
                lines.push(String::new());
            }
        }
        let nl = if rng.below(5) == 0 { "\r\n" } else { "\n" };
        let mut text = lines.join(nl);
        if rng.below(5) != 0 && !text.is_empty() {
            text.push_str(nl);
        }
        if rng.below(10) == 0 {
            text.insert(0, '\u{feff}');
        }
        check_fill_in(&text, &reference);
        assert_eq!(
            crate::edit::fill_in_unchecked(&text, &reference).as_deref(),
            Some(crate::edit::fill_in(&text, &reference).as_str()),
            "refused by the last check: {text:?}"
        );
        let filled = crate::edit::fill_in(&text, &reference);
        assert!(filled.contains("\n[keybinds]"), "{filled}");
    }
}

/// Broken, this shows fill-in panicking on, or going wrong with, a
/// reference of random fragments (a damaged or hostile one): it must
/// still keep every byte of the file, be idempotent and never change what
/// the file means.
#[test]
fn fill_in_survives_any_reference() {
    let mut rng = Rng(0x00ef_e2e1);
    for _ in 0..1_000 {
        let mut text = String::new();
        let mut reference = String::new();
        for _ in 0..rng.below(20) {
            text.push_str(TOKENS[rng.below(TOKENS.len())]);
        }
        for _ in 0..rng.below(40) {
            reference.push_str(TOKENS[rng.below(TOKENS.len())]);
        }
        check_fill_in(&text, &reference);
    }
}
