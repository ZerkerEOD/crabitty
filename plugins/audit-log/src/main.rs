//! The audit-log service process (plugins spec 12.2), and an offline
//! verifier.
//!
//! - Started by the plugin host through the sandbox launcher (the RPC
//!   channel named by `<ENV_PREFIX>_RPC_FD` or `<ENV_PREFIX>_RPC_HANDLES`),
//!   it is the service: the working directory is its data directory.
//! - `audit-log verify <dir|export>... [--pubkey HEX|--pubkey-file FILE]
//!   [--anchor SEQ:HASH] [--require-signed]` checks logs offline (FORMAT.md
//!   section 5): an export, one chain's folder, or a data folder with every
//!   chain in it and the links between them (the anchor applies to the
//!   main chain). It prints one result per chain, after a line naming the
//!   folder or file when several are given, and exits 0 when all verify, 1
//!   at a break (a fork included), 2 on a usage or read error. A key and
//!   an anchor belong to one log: with them only one folder or file is
//!   taken. The helper program's `audit verify` runs this command on the
//!   window's and the daemon's data folders.
//! - `audit-log scan-recordings <folder|file>… [--pattern REGEX]…` reads
//!   recordings (`.cast` files; a folder's own and those of its
//!   `recordings` folder) and runs today's redaction rules, plus the
//!   patterns given, on their output, writing nothing: it prints the file
//!   and line numbers of each match that is more than a marker written
//!   when it was recorded, and the rule, never the text. Exits 0 when
//!   nothing is found, 1 when something is, 2 on a usage or read error.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use crabitty_plugin_audit_log::chain;
use crabitty_plugin_audit_log::service::Service;
use crabitty_plugin_audit_log::verify::{self, Options};
use crabitty_plugin_rpc::client::{Incoming, PluginConn, env_var};

const USAGE: &str = "usage: audit-log verify <data-dir|log-dir|export-file>... [--pubkey HEX | --pubkey-file FILE] [--anchor SEQ:HASH] [--require-signed]\n       audit-log scan-recordings <folder|file>... [--pattern REGEX]...";

/// A name from the disk, printable on a terminal.
fn shown(p: &std::path::Path) -> String {
    p.display()
        .to_string()
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The recordings `path` names: itself when a file, else the `.cast`
/// files in it and in its `recordings` folder, sorted.
fn recordings_in(path: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    if !path.is_dir() {
        return Ok(vec![path.to_owned()]);
    }
    let mut files = Vec::new();
    for dir in [path.to_owned(), path.join("recordings")] {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "cast") && p.is_file() {
                files.push(p);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn scan_cli(args: &[String]) -> ExitCode {
    use crabitty_plugin_audit_log::cast;
    use crabitty_plugin_audit_log::redact::Redactor;

    let mut paths = Vec::new();
    let mut patterns = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pattern" => match it.next() {
                Some(p) => patterns.push(p.clone()),
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            },
            p if !p.starts_with("--") => paths.push(std::path::PathBuf::from(p)),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    if paths.is_empty() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let (red, rejected) = Redactor::with_user(&patterns);
    if let Some(r) = rejected.first() {
        eprintln!("pattern {} cannot be used: {}", r.index + 1, r.reason);
        return ExitCode::from(2);
    }
    let mut files = Vec::new();
    for p in &paths {
        match recordings_in(p) {
            Ok(f) => files.extend(f),
            Err(e) => {
                eprintln!("{}: {e}", shown(p));
                return ExitCode::from(2);
            }
        }
    }
    let (mut read, mut holding, mut failed) = (0u64, 0u64, false);
    for f in &files {
        let res = std::fs::File::open(f).and_then(|h| cast::scan(&red, std::io::BufReader::new(h)));
        match res {
            Ok(s) => {
                read += 1;
                if !s.found.is_empty() {
                    holding += 1;
                }
                for x in &s.found {
                    let at = if x.first == x.last {
                        format!("line {}", x.first)
                    } else {
                        format!("lines {} to {}", x.first, x.last)
                    };
                    println!(
                        "{}: {at}: the rule {} matches text that is not hidden",
                        shown(f),
                        x.rule
                    );
                }
                if s.skipped > 0 {
                    println!(
                        "{}: {} lines could not be read as a recording's events and were skipped",
                        shown(f),
                        s.skipped
                    );
                }
            }
            Err(e) => {
                eprintln!("{}: {e}", shown(f));
                failed = true;
            }
        }
    }
    if read == 0 && !failed {
        println!("No recordings were found there.");
    } else {
        let files_word = if read == 1 { "recording" } else { "recordings" };
        let held = match holding {
            0 => "none holds".to_owned(),
            1 => "1 holds".to_owned(),
            n => format!("{n} hold"),
        };
        println!(
            "Read {read} {files_word}: {held} text that a redaction rule matches and that is not hidden."
        );
    }
    if failed {
        ExitCode::from(2)
    } else if holding > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn verify_cli(args: &[String]) -> ExitCode {
    ExitCode::from(verify_code(args))
}

/// [`verify_cli`]'s exit status: 0 when every log verifies, 1 at a break,
/// 2 on a usage or read error (before a break: a log that could not be
/// read is not known to be whole).
fn verify_code(args: &[String]) -> u8 {
    let mut paths = Vec::new();
    let mut opts = Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pubkey" | "--pubkey-file" => {
                let Some(v) = it.next() else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                let text = if a == "--pubkey" {
                    v.clone()
                } else {
                    match std::fs::read_to_string(v) {
                        Ok(t) => t
                            .lines()
                            .find(|l| chain::unhex::<32>(l.trim()).is_some())
                            .unwrap_or("")
                            .to_owned(),
                        Err(e) => {
                            eprintln!("{v}: {e}");
                            return 2;
                        }
                    }
                };
                match chain::unhex::<32>(text.trim()) {
                    Some(k) => opts.expected_key = Some(k),
                    None => {
                        eprintln!("the public key must be 64 lower-case hex digits");
                        return 2;
                    }
                }
            }
            "--anchor" => match it.next().and_then(|v| verify::parse_anchor(v)) {
                Some(x) => opts.anchor = Some(x),
                None => {
                    eprintln!("the anchor is <seq>:<64 hex digits>");
                    return 2;
                }
            },
            "--require-signed" => opts.require_signed = true,
            p if !p.starts_with("--") => paths.push(p.to_owned()),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
    }
    if paths.is_empty() {
        eprintln!("{USAGE}");
        return 2;
    }
    if paths.len() > 1 && (opts.expected_key.is_some() || opts.anchor.is_some()) {
        eprintln!(
            "--pubkey, --pubkey-file and --anchor belong to one log: give one folder or file with them"
        );
        return 2;
    }
    let several = paths.len() > 1;
    let (mut broken, mut failed) = (false, false);
    for path in &paths {
        if several {
            println!("{}:", shown(std::path::Path::new(path)));
        }
        match verify::verify_path(std::path::Path::new(path), &opts) {
            Ok(r) => {
                print!("{r}");
                broken |= !r.ok();
            }
            Err(e) => {
                eprintln!("{path}: {e}");
                failed = true;
            }
        }
    }
    if failed {
        2
    } else if broken {
        1
    } else {
        0
    }
}

fn serve() -> ExitCode {
    let sdk = format!("audit-log/{}", crabitty_plugin_audit_log::VERSION);
    let mut conn = match PluginConn::from_env(
        crabitty_brand::ENV_PREFIX,
        crabitty_plugin_api::API_VERSION,
        &sdk,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("audit-log: no channel to the host: {e}");
            return ExitCode::from(2);
        }
    };
    let data = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let mut svc = Service::new(data);
    loop {
        match conn.next_incoming() {
            Ok(Incoming::Call {
                channel,
                name,
                args,
            }) => {
                let resp = svc.handle(&mut conn, &name, &args);
                // The reader thread keeps the index of this log up to date
                // while idle.
                svc.audit_grew();
                if conn.reply(channel, &resp).is_err() {
                    svc.close_without_host();
                    return ExitCode::SUCCESS;
                }
            }
            Ok(Incoming::Shutdown) => {
                // A host that deactivated the plugin first has ended the
                // session already; one that did not is quitting.
                svc.quit(&mut conn);
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                // The host is gone: close the session without it.
                eprintln!("audit-log: channel closed ({e})");
                svc.close_without_host();
                return ExitCode::SUCCESS;
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("verify") {
        return verify_cli(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("scan-recordings") {
        return scan_cli(&args[1..]);
    }
    if std::env::var_os(env_var(crabitty_brand::ENV_PREFIX)).is_some() {
        return serve();
    }
    eprintln!("{USAGE}\n(without arguments it is a service plugin the host starts)");
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::verify_code;

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| (*s).to_owned()).collect()
    }

    // Broken, this would show `verify` taking a key or an anchor for two
    // logs at once, or reporting a folder it could not read as whole.
    #[test]
    fn verify_takes_several_folders_but_a_key_for_one() {
        let missing =
            std::env::temp_dir().join(format!("audit-verify-none-{}", std::process::id()));
        let a = missing.join("a").display().to_string();
        let b = missing.join("b").display().to_string();
        // Two folders that cannot be read: a read error, not a pass.
        assert_eq!(verify_code(&words(&["--require-signed", &a, &b])), 2);
        // A key with two logs is refused before anything is read.
        let key = "00".repeat(32);
        assert_eq!(verify_code(&words(&["--pubkey", &key, &a, &b])), 2);
        assert_eq!(
            verify_code(&words(&["--anchor", &format!("1:{key}"), &a, &b])),
            2
        );
        // No folder: a usage error.
        assert_eq!(verify_code(&words(&["--require-signed"])), 2);
    }
}
