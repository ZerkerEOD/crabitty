//! Prints the symbol of standard input as text, one row per line, `#`
//! dark and `.` light, no quiet zone: with the chosen mask, or with the
//! mask given as the only argument (0 to 7). Used to decode this crate's
//! output with an external reader when recording the fixtures
//! (`tests/golden/COMMANDS.txt`).
//!
//! ```text
//! qr_dump [MASK] < input
//! ```

use std::io::Read;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        eprintln!("reading standard input: {e}");
        return ExitCode::FAILURE;
    }
    let mask = std::env::args().nth(1).map(|a| a.parse::<u8>());
    let m = match mask {
        None => crabitty_qr::encode(&input),
        Some(Ok(k)) if k < 8 => crabitty_qr::encode_with_mask(&input, k),
        Some(_) => {
            eprintln!("usage: qr_dump [MASK 0-7] < input");
            return ExitCode::FAILURE;
        }
    };
    let m = match m {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut out = String::with_capacity(m.size * (m.size + 1));
    for y in 0..m.size {
        for x in 0..m.size {
            out.push(if m.get(x, y) { '#' } else { '.' });
        }
        out.push('\n');
    }
    print!("{out}");
    ExitCode::SUCCESS
}
