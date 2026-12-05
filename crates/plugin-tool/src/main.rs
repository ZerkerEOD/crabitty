//! The plugin helper executable (`docs/specs/plugins.md` section 9.6).
//!
//! Users reach it as `<helper> plugin <command>`, or as `<launcher>
//! +plugin <command>` where the helper is not installed; either execs this
//! binary with the same arguments. The GUI runs `compile` (AOT cache)
//! and `sandbox-exec` (service plugins on Linux and macOS).
//!
//! Skeleton: `check` and `verify` work; the other commands are specified
//! and print that they are not implemented yet (exit status 2).

// `unsafe` stays denied; only the launcher's system calls opt in
// (`sandbox_exec::linux::sys` and `sandbox_exec::macos::sys`, each block
// with its safety argument).
#![deny(unsafe_code)]

mod sandbox_exec;

use std::process::ExitCode;

use crabitty_plugin_api::{Manifest, PluginKind, TrustLevel};

mod aot;
mod askpass;
mod net_fetch;
mod notify_desktop;
mod outdated;
mod pkg;
mod registry;
mod registry_env;
mod search;
mod secret;

const COMMANDS: &[(&str, &str)] = &[
    ("list", "installed plugins, state and trust"),
    ("info ID", "manifest, capabilities and grants of a plugin"),
    (
        "install FILE|ID",
        "install from a package file or the registry (asks first)",
    ),
    (
        "update [ID]",
        "update from the registry (asks for new capabilities)",
    ),
    ("remove ID [--purge]", "uninstall (and delete its data)"),
    ("enable ID", "enable (live in running windows)"),
    ("disable ID", "disable (live in running windows)"),
    (
        "grants ID [--revoke CAP]",
        "show or revoke capability grants",
    ),
    (
        "search [--offline] TEXT",
        "search the configured registry (network, on request only)",
    ),
    (
        "outdated [--offline]",
        "list registry updates for installed plugins (network, on request only)",
    ),
    (
        "registry [key KEY]",
        "show the configured registry, or pin its signing key",
    ),
    ("sync", "install exactly what plugins.lock pins"),
    ("dev DIR", "load an unpacked plugin in developer mode"),
    (
        "check DIR|plugin.toml",
        "validate a manifest and show what it would be granted",
    ),
    ("verify FILE SIG --key KEY", "verify a package signature"),
    ("pack DIR OUT", "write a plugin directory as a package"),
    (
        "sign FILE --key SECRET_KEY",
        "sign a package (minisign format, statement in the trusted comment)",
    ),
    (
        "compile IN.wasm OUT.cwasm",
        "internal: compile a component for the AOT cache",
    ),
    (
        "gc --cache DIR",
        "internal: remove unused artefacts from the AOT cache",
    ),
    (
        "sandbox-exec ...",
        "internal: start a service plugin in the OS sandbox",
    ),
];

/// The usage text: the helper's spelling first, then the launcher's,
/// which does the same where the helper is not installed.
fn usage() -> String {
    let mut s = format!(
        "usage: {} plugin <command>\n       {} +plugin <command>\n\ncommands:\n",
        crabitty_brand::HELPER_BINARY_NAME,
        crabitty_brand::BINARY_NAME
    );
    for (c, d) in COMMANDS {
        s.push_str(&format!("  {c:<28} {d}\n"));
    }
    s
}

fn check(path: &str) -> ExitCode {
    let p = std::path::Path::new(path);
    let file = if p.is_dir() {
        p.join("plugin.toml")
    } else {
        p.to_path_buf()
    };
    let bytes = match std::fs::read(&file) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{}: {e}", file.display());
            return ExitCode::from(1);
        }
    };
    match Manifest::parse(&bytes) {
        Ok(m) => {
            println!("{} {} ({:?}), api {}", m.id, m.version, m.kind, m.api);
            println!("capability                                  risk    trusted     untrusted");
            for c in &m.capabilities {
                println!(
                    "{:<43} {:<7} {:<11} {:?}",
                    c.to_string(),
                    format!("{:?}", c.risk()),
                    format!("{:?}", c.grant(TrustLevel::Trusted, m.kind)),
                    c.grant(TrustLevel::Unsigned, m.kind)
                );
            }
            if m.kind == PluginKind::Service {
                println!("service plugin: runs as a separate sandboxed process");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}: {e}", file.display());
            ExitCode::from(1)
        }
    }
}

fn verify(args: &[String]) -> ExitCode {
    let (Some(file), Some(sig), Some("--key"), Some(key)) = (
        args.first(),
        args.get(1),
        args.get(2).map(String::as_str),
        args.get(3),
    ) else {
        eprintln!("usage: verify FILE SIG --key KEY");
        return ExitCode::from(2);
    };
    let (data, sig) = match (std::fs::read(file), std::fs::read_to_string(sig)) {
        (Ok(d), Ok(s)) => (d, s),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    match crabitty_plugin_package::signature::verify_detached(&data, &sig, &[key.as_str()]) {
        Ok((_, comment)) => {
            println!("good signature; trusted comment: {comment}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    // The uid rule: one account, before anything else.
    if let Err(m) = crabitty_privilege::uid::check() {
        eprintln!("{}: {m}", crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
        return ExitCode::FAILURE;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Started by a brokered ssh as its askpass helper (the prompt is the
    // only argument, not a command).
    if askpass::requested() {
        return askpass::main(&args);
    }
    match args.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => {
            print!("{}", usage());
            ExitCode::SUCCESS
        }
        Some("--version") => {
            println!(
                "{} {} (plugin API {})",
                crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
                env!("CARGO_PKG_VERSION"),
                crabitty_plugin_api::API_VERSION
            );
            ExitCode::SUCCESS
        }
        Some("check") => match args.get(1) {
            Some(p) => check(p),
            None => {
                eprintln!("usage: check DIR|plugin.toml");
                ExitCode::from(2)
            }
        },
        Some("verify") => verify(&args[1..]),
        Some("sandbox-exec") => sandbox_exec::main(&args[1..]),
        Some("compile") => aot::compile(&args[1..]),
        Some("gc") => aot::gc(&args[1..]),
        Some("net-fetch") => net_fetch::main(&args[1..]),
        Some("secret") => secret::main(&args[1..]),
        Some("notify-desktop") => notify_desktop::main(&args[1..]),
        Some("search") => search::run(&args[1..]),
        Some("outdated") => outdated::run(&args[1..]),
        Some("registry") => registry::run(&args[1..]),
        Some(cmd) if let Some(code) = pkg::dispatch(cmd, &args[1..]) => code,
        Some(cmd)
            if COMMANDS
                .iter()
                .any(|(c, _)| c.split(' ').next() == Some(cmd)) =>
        {
            eprintln!(
                "{}: `{cmd}` is not implemented yet (Phase 4 skeleton)",
                crabitty_brand::PLUGIN_TOOL_BINARY_NAME
            );
            ExitCode::from(2)
        }
        Some(other) => {
            eprintln!("unknown command {other:?}\n\n{}", usage());
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    /// Broken, the usage text would send people to the launcher's spelling
    /// only, or name the helper second, or hard-code a name the brand does
    /// not give.
    #[test]
    fn the_usage_names_the_helper_first_and_the_launcher_second() {
        let u = super::usage();
        let mut lines = u.lines();
        assert_eq!(
            lines.next(),
            Some(
                format!(
                    "usage: {} plugin <command>",
                    crabitty_brand::HELPER_BINARY_NAME
                )
                .as_str()
            )
        );
        assert_eq!(
            lines.next().map(str::trim),
            Some(format!("{} +plugin <command>", crabitty_brand::BINARY_NAME).as_str())
        );
    }
}
