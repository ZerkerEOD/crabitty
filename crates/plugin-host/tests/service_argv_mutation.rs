//! Hostile argument vectors and globs (spec 14.2: "the broker's glob
//! matcher and the ssh argv schema" are fuzzed): a deterministic mutation
//! run on stable Rust. Nothing may panic, and no accepted argument vector
//! may carry a refused option, however it is spelled or clustered.

use std::path::Path;

use crabitty_plugin_host::service_argv::{PathRules, check};
use crabitty_plugin_host::service_fs::{glob_matches, wildcard};
use crabitty_plugin_rpc::api::WitError;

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

const WORDS: &[&str] = &[
    "-o",
    "-oProxyCommand=sh",
    "ProxyCommand=nc %h %p",
    "proxycommand x",
    "LocalCommand=x",
    "PermitLocalCommand=yes",
    "KnownHostsCommand=x",
    "Match exec x",
    "PKCS11Provider=/tmp/x.so",
    "-oEnableEscapeCommandline=yes",
    "ProxyJump=$(id)",
    "-F",
    "/tmp/evil",
    "~/.ssh/config",
    "-vF",
    "-L",
    "8080:h:80",
    "-vL8080:h:80",
    "-D",
    "-R",
    "-S",
    "-E",
    "-G",
    "-V",
    "--",
    "web1",
    "-",
    "-v",
    "-i",
    "~/.ssh/id_ed25519",
    "-t",
    "ed25519",
    "-f",
    "-w",
    "/tmp/x.so",
    "-l",
    "-K",
    "-oControlMaster=auto",
    "ControlPath=/tmp/c",
    "-J",
    "-oProxyJump=x",
    "",
    "-oIdentityAgent=/tmp/a",
    "StrictHostKeyChecking=no",
    "%d",
    "${HOME}",
    "-\u{0}",
    "-é",
    "-:",
];

/// Lower-cased command-line words an accepted ssh argv must never hold
/// before `--`.
const FORBIDDEN: &[&str] = &[
    "proxycommand",
    "localcommand",
    "permitlocalcommand",
    "knownhostscommand",
    "match",
    "pkcs11provider",
    "enableescapecommandline=yes",
    "proxyjump=$",
    "controlmaster=auto",
    "identityagent=/",
    "stricthostkeychecking=no",
];

/// An independent reading of ssh's getopt (the option string of OpenSSH's
/// `ssh`): every option letter with its value, up to `--` or the first
/// operand.
fn ssh_options(args: &[String]) -> Vec<(char, String)> {
    const TAKES: &str = "bceilmopBDEFIJLOPQRSWw";
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" || !a.starts_with('-') || a == "-" {
            break;
        }
        let chars: Vec<char> = a.chars().skip(1).collect();
        for (j, c) in chars.iter().enumerate() {
            if TAKES.contains(*c) {
                let rest: String = chars[j + 1..].iter().collect();
                let v = if rest.is_empty() {
                    i += 1;
                    args.get(i).cloned().unwrap_or_default()
                } else {
                    rest
                };
                out.push((*c, v));
                break;
            }
            out.push((*c, String::new()));
        }
        i += 1;
    }
    out
}

fn rules_check(program: &str, args: &[String]) -> Result<(), WitError> {
    let read = |p: &str| {
        if p.starts_with("~/.ssh/") {
            Ok(())
        } else {
            Err(WitError::Denied("fs.read".into()))
        }
    };
    let write = read;
    let rules = PathRules {
        read: &read,
        write: &write,
        runtime_dir: None,
    };
    check(program, args, &rules)
}

#[test]
fn mutated_argv_never_smuggles_an_option() {
    let mut rng = Rng(0xa5a5_1234_dead_beef);
    let mut accepted = 0;
    for _ in 0..60_000 {
        let n = rng.below(8);
        let mut args: Vec<String> = (0..n)
            .map(|_| WORDS[rng.below(WORDS.len())].to_owned())
            .collect();
        // Occasionally glue two words into one cluster.
        if args.len() >= 2 && rng.below(3) == 0 {
            let i = rng.below(args.len() - 1);
            let b = args.remove(i + 1);
            args[i].push_str(b.trim_start_matches('-'));
        }
        for program in ["ssh", "ssh-keygen", "ssh-add", "sh"] {
            if rules_check(program, &args).is_ok() {
                accepted += 1;
                assert_ne!(program, "sh");
                if program == "ssh" {
                    for (flag, value) in ssh_options(&args) {
                        assert!(
                            !"LDRMAXYfw".contains(flag),
                            "{args:?} accepted with -{flag}"
                        );
                        if flag == 'o' {
                            let v = value.to_lowercase();
                            for f in FORBIDDEN {
                                assert!(!v.starts_with(f), "{args:?} accepted with -o {v}");
                            }
                        }
                    }
                }
            }
        }
    }
    println!("{accepted} accepted argument vectors");
    assert!(accepted > 100);
}

#[test]
fn mutated_globs_never_panic() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let parts = [
        "~", "/", "*", ".ssh", "..", ".", "a*b", "**", "x", "\u{0}", "é", "config",
    ];
    let home = Path::new("/home/u");
    for _ in 0..50_000 {
        let g: String = (0..rng.below(8))
            .map(|_| parts[rng.below(parts.len())])
            .collect();
        let p: String = (0..rng.below(8))
            .map(|_| parts[rng.below(parts.len())])
            .collect();
        let _ = glob_matches(&g, Path::new(&p), home);
        let _ = wildcard(&g, &p);
        // A pattern without `*` matches exactly itself.
        if !g.contains('*') {
            assert_eq!(wildcard(&g, &p), g == p);
        }
        assert!(wildcard("*", &p));
    }
}
