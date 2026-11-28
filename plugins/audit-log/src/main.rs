//! The audit-log service process (plugins spec 12.2), and an offline
//! verifier.
//!
//! - Started by the plugin host through the sandbox launcher (the RPC
//!   channel named by `<ENV_PREFIX>_RPC_FD` or `<ENV_PREFIX>_RPC_HANDLES`),
//!   it is the service: the working directory is its data directory.
//! - `audit-log verify <dir|export> [--pubkey HEX|--pubkey-file FILE]
//!   [--anchor SEQ:HASH] [--require-signed]` checks a log offline (FORMAT.md
//!   section 5): an export, one chain's folder, or a data folder with every
//!   chain in it and the links between them (the anchor applies to the
//!   main chain). It prints one result per chain and exits 0 when all
//!   verify, 1 at a break (a fork included), 2 on a usage or read error.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use crabitty_plugin_audit_log::chain;
use crabitty_plugin_audit_log::service::Service;
use crabitty_plugin_audit_log::verify::{self, Options};
use crabitty_plugin_rpc::client::{Incoming, PluginConn, env_var};

const USAGE: &str = "usage: audit-log verify <data-dir|log-dir|export-file> [--pubkey HEX | --pubkey-file FILE] [--anchor SEQ:HASH] [--require-signed]";

fn verify_cli(args: &[String]) -> ExitCode {
    let mut path = None;
    let mut opts = Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pubkey" | "--pubkey-file" => {
                let Some(v) = it.next() else {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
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
                            return ExitCode::from(2);
                        }
                    }
                };
                match chain::unhex::<32>(text.trim()) {
                    Some(k) => opts.expected_key = Some(k),
                    None => {
                        eprintln!("the public key must be 64 lower-case hex digits");
                        return ExitCode::from(2);
                    }
                }
            }
            "--anchor" => match it.next().and_then(|v| verify::parse_anchor(v)) {
                Some(x) => opts.anchor = Some(x),
                None => {
                    eprintln!("the anchor is <seq>:<64 hex digits>");
                    return ExitCode::from(2);
                }
            },
            "--require-signed" => opts.require_signed = true,
            p if path.is_none() && !p.starts_with("--") => path = Some(p.to_owned()),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(path) = path else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match verify::verify_path(std::path::Path::new(&path), &opts) {
        Ok(r) => {
            print!("{r}");
            if r.ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("{path}: {e}");
            ExitCode::from(2)
        }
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
    if std::env::var_os(env_var(crabitty_brand::ENV_PREFIX)).is_some() {
        return serve();
    }
    eprintln!("{USAGE}\n(without arguments it is a service plugin the host starts)");
    ExitCode::from(2)
}
