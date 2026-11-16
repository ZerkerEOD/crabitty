//! A stand-in for a running instance, for measuring the client side of the
//! warm path (daily-driver spec 19.1) before the GTK shell serves the
//! endpoint itself: binds the endpoint of this environment
//! (`XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY`/`DISPLAY`), answers every request
//! `Done` from a "UI thread" woken like the shell's, prints one line per
//! request with the time from the request read to the reply, and exits
//! after `N` requests (first argument, default 100). The time `bind` took
//! goes to standard error.
//!
//! ```text
//! XDG_RUNTIME_DIR=/some/private/dir cargo run --release -p <ipc crate> --example stand_in_instance -- 50
//! ```

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(100);
    // The workspace shares one version, so this matches the launcher's.
    let version = env!("CARGO_PKG_VERSION");
    let t = std::time::Instant::now();
    let listener = hermitty_ipc::Listener::bind().expect("bind");
    eprintln!("bind {} us", t.elapsed().as_micros());
    let (tx, rx) = mpsc::channel::<()>();
    let tx = Mutex::new(tx);
    let server = Arc::new(
        listener
            .serve(version, move || {
                let _ = tx.lock().map(|t| t.send(()));
            })
            .expect("serve"),
    );
    println!("ready");
    let mut served = 0;
    while served < n && rx.recv().is_ok() {
        while let Some(incoming) = server.try_next() {
            let received = incoming.received;
            incoming.reply(hermitty_ipc::Response::Done);
            println!("served {} us", received.elapsed().as_micros());
            served += 1;
        }
    }
}
