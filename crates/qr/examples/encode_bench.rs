//! The QR budget (`docs/specs/supporter-services.md` 22: encode a URI of
//! the largest size version 25 holds in at most 5 ms).
//!
//! Encodes a pairing-URI-like input of [`crabitty_qr::MAX_BYTES`] bytes
//! (version 25; the spec's "1 000-byte URI" does not fit version 25 at
//! level M, whose byte capacity is 997) `N` times (default 200) and
//! prints the median, p95 and maximum time per encode, then exits 1 if the
//! median is over the budget.
//!
//! ```text
//! encode_bench [N]
//! ```
//!
//! Run a release build for numbers to report.

use std::process::ExitCode;
use std::time::{Duration, Instant};

const BUDGET: Duration = Duration::from_millis(5);

fn main() -> ExitCode {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(200)
        .max(1);
    let mut input = b"pair:v1?d=AAECAwQFBgcICQoLDA0ODw&n=host&e=192.0.2.1:7443&t=".to_vec();
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    while input.len() < crabitty_qr::MAX_BYTES {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        input.push(
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"[(x % 64) as usize],
        );
    }
    let mut times = Vec::with_capacity(n);
    let mut size = 0;
    for _ in 0..n {
        let t = Instant::now();
        let m = crabitty_qr::encode(&input).expect("fits version 25");
        times.push(t.elapsed());
        size = m.size;
    }
    times.sort();
    let median = times[n / 2];
    let p95 = times[(n * 95 / 100).min(n - 1)];
    let max = times[n - 1];
    println!(
        "encode {} bytes -> {size} modules per side: median {median:?}, p95 {p95:?}, max {max:?} ({n} runs; budget {BUDGET:?})",
        input.len()
    );
    if median > BUDGET {
        println!("over budget");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
