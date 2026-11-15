//! Writes the throughput streams (`ascii.txt`, `mixed.txt`) used by the
//! in-process benchmark (`examples/throughput.rs`) and by end-to-end `cat`
//! measurements (ADR 0117), plus their CRLF variants for `stty -opost` runs.
//!
//! Usage (from `crates/vt-core`): `cargo run --release --example streamgen -- DIR [MiB]`
//! (default 256 MiB per stream).

#[path = "common/streams.rs"]
#[allow(dead_code)]
mod streams;

use std::io::Write;

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next() else {
        eprintln!("usage: streamgen DIR [MiB]");
        std::process::exit(2);
    };
    let mib: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(256);
    let target = mib << 20;
    std::fs::create_dir_all(&dir)?;
    for kind in [streams::Kind::Ascii, streams::Kind::Mixed] {
        let block = streams::block(kind);
        let n = streams::repeats(block.len(), target);
        let crlf: Vec<u8> = block.iter().fold(Vec::new(), |mut v, &b| {
            if b == b'\n' {
                v.push(b'\r');
            }
            v.push(b);
            v
        });
        for (suffix, data) in [("", &block), ("_crlf", &crlf)] {
            let path = format!("{dir}/{}{suffix}.txt", kind.name());
            let mut f = std::io::BufWriter::new(std::fs::File::create(&path)?);
            for _ in 0..n {
                f.write_all(data)?;
            }
            f.flush()?;
            println!(
                "{path}: {} bytes ({n} x {}-byte block, fnv1a {:016x})",
                n * data.len(),
                data.len(),
                streams::fingerprint(data)
            );
        }
        let esc = block.iter().filter(|&&b| b == 0x1b).count();
        let nonascii = block.iter().filter(|&&b| b >= 0x80).count();
        let lines = block.iter().filter(|&&b| b == b'\n').count();
        println!(
            "  per block: {lines} lines, {esc} ESC, {:.1}% non-ASCII bytes",
            100.0 * nonascii as f64 / block.len() as f64
        );
    }
    Ok(())
}
