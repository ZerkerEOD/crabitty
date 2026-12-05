//! `facts <probe>`: small programs that ask Windows how it behaves and
//! print `FACT <name>: <answer>` lines. A "no" is an answer, never a
//! failure: every probe exits 0 unless it could not run at all, and every
//! wait is bounded.
//!
//! Started under the name `probe` (copied to `probe.com` or `probe.exe`),
//! it prints which file ran, waits one second and exits with code 42.

#[cfg(windows)]
mod client;
#[cfg(windows)]
mod guest;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod p1;
#[cfg(windows)]
mod p2;
#[cfg(windows)]
mod p3;
#[cfg(windows)]
mod p8;
#[cfg(windows)]
mod pc;
#[cfg(windows)]
mod util;
#[cfg(windows)]
mod who;

#[cfg(windows)]
fn main() {
    let exe = std::env::current_exe().ok();
    let stem = exe
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().to_lowercase());
    if stem.as_deref() == Some("probe") {
        let name = exe
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        println!("PROBE-RAN {name}");
        std::thread::sleep(std::time::Duration::from_secs(1));
        std::process::exit(42);
    }
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--out") && args.len() > 1 {
        util::set_sink(&args[1]);
        args.drain(..2);
    }
    let Some(what) = args.first().cloned() else {
        eprintln!("usage: facts <probe> [args]");
        std::process::exit(2);
    };
    let rest = &args[1..];
    match what.as_str() {
        "whoami" => who::run(rest),
        "p1" => p1::run(),
        "p2" => p2::run(),
        "p3" => p3::run(rest),
        "asmedium" => p3::as_medium(rest),
        "p8" => p8::run(),
        "host" => host::run(rest),
        "client" => client::run(rest),
        "count" => p2::count_program(rest),
        "runas" => guest::runas(rest),
        "p6server" => guest::p6server(rest),
        "guestprobe" => guest::guestprobe(rest),
        "listpipes" => guest::listpipes(rest),
        other => {
            eprintln!("unknown probe {other}");
            std::process::exit(2);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("these probes run on Windows only");
}
