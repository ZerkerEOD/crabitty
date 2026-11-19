//! `registry [key KEY]` (plugins spec 10.2): shows the configured registry
//! (URL, pinned key fingerprint, highest serial seen, age of the cached
//! index) without any request, or pins the registry's signing key. The key
//! comes from the registry's operator over a channel the user trusts; its
//! fingerprint is printed so it can be compared. Pinning makes no request.

use std::process::ExitCode;

use crabitty_plugin_registry::key_fingerprint;

use crate::registry_env;

/// Runs `registry`.
pub fn run(args: &[String]) -> ExitCode {
    let mut client = match registry_env::open(true) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", registry_env::plain(&e));
            return ExitCode::from(1);
        }
    };
    match args.first().map(String::as_str) {
        None => {
            let Some(base) = client.base() else {
                println!("no plugin registry is configured (plugins.registry_url is empty)");
                return ExitCode::SUCCESS;
            };
            let r = client.record();
            println!("registry  {base}");
            match &r.key {
                Some(k) => println!(
                    "key       {}",
                    key_fingerprint(k).unwrap_or_else(|| "(unreadable)".into())
                ),
                None => println!("key       not pinned (registry key KEY)"),
            }
            println!("serial    {}", r.serial);
            if let Some(g) = r.generated {
                let days = registry_env::now().saturating_sub(g) / 86_400;
                println!("index     generated {days} days ago");
            }
            ExitCode::SUCCESS
        }
        Some("key") => {
            let Some(key) = args.get(1) else {
                eprintln!("usage: registry key KEY");
                return ExitCode::from(2);
            };
            let previous = client.record().key.clone();
            match client.pin_key(key) {
                Ok(fp) => {
                    if previous.is_some_and(|p| p != key.trim()) {
                        eprintln!("warning: this replaces the previously pinned registry key");
                    }
                    println!("pinned registry key {fp}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{}", registry_env::plain(&e));
                    ExitCode::from(1)
                }
            }
        }
        Some(other) => {
            eprintln!("unknown argument {other:?}\nusage: registry [key KEY]");
            ExitCode::from(2)
        }
    }
}
