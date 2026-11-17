//! Replays the `plain_response` fuzz target's committed seeds and
//! regressions (`fuzz/seeds/plain_response`, `fuzz/regressions/plain_response`)
//! through the same body the fuzz binary runs, on the stable toolchain
//! (remote-sessions spec 15.4; `just fuzz-regressions`). The tool is a
//! binary, so the parser module is included by path, as the fuzz target
//! does.

#[path = "../src/net_fetch/plain_http.rs"]
mod plain_http;

use std::path::{Path, PathBuf};

fn fuzz_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for sub in ["seeds/plain_response", "regressions/plain_response"] {
        let dir = fuzz_dir().join(sub);
        let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let data = std::fs::read(e.path()).unwrap();
            let r = std::panic::catch_unwind(|| plain_http::fuzz_check(&data));
            assert!(r.is_ok(), "{} panics", e.path().display());
            n += 1;
        }
    }
    assert!(n >= 10, "only {n} seeds under {}", fuzz_dir().display());
}

/// The seeds: two little-endian bytes of body limit, then the response.
fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let with = |limit: u16, raw: &[u8]| {
        let mut v = limit.to_le_bytes().to_vec();
        v.extend_from_slice(raw);
        v
    };
    vec![
        ("empty", Vec::new()),
        (
            "length",
            with(1024, b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-A: b\r\n\r\nhello"),
        ),
        (
            "chunked",
            with(
                1024,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;ext=1\r\nabc\r\n2\r\nde\r\n0\r\nTrailer: x\r\n\r\n",
            ),
        ),
        (
            "to-close",
            with(64, b"HTTP/1.0 404 Not Found\r\nServer: s\r\n\r\nnot here"),
        ),
        ("no-content", with(0, b"HTTP/1.1 204 No Content\r\n\r\n")),
        (
            "over-limit",
            with(4, b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\nabc"),
        ),
        (
            "chunk-huge",
            with(
                100,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffff\r\nab",
            ),
        ),
        (
            "chunk-truncated",
            with(
                1000,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n80\r\nab",
            ),
        ),
        ("not-http", with(100, b"SSH-2.0-x\r\n\r\n")),
        ("bad-status", with(100, b"HTTP/1.1 +20 OK\r\n\r\n")),
        (
            "header-injection",
            with(100, b"HTTP/1.1 200 OK\r\nX: a\rEvil: 1\r\nBad Name: x\r\n\r\n"),
        ),
        (
            "length-sign",
            with(100, b"HTTP/1.1 200 OK\r\nContent-Length: +3\r\n\r\nabc"),
        ),
    ]
}

#[test]
fn the_seeds_on_disk_are_current() {
    let dir = fuzz_dir().join("seeds/plain_response");
    for (name, bytes) in seeds() {
        let on_disk = std::fs::read(dir.join(name)).unwrap_or_default();
        assert_eq!(on_disk, bytes, "{name}: run write_fuzz_seeds");
    }
}

#[test]
fn seeds_parse_as_expected() {
    let parse = |raw: &[u8], max| plain_http::parse_response(raw, max);
    for (name, data) in seeds() {
        if data.len() < 2 {
            continue;
        }
        let max = usize::from(u16::from_le_bytes([data[0], data[1]]));
        let r = parse(&data[2..], max);
        let ok = matches!(
            name,
            "length" | "chunked" | "to-close" | "no-content"
        );
        assert_eq!(r.is_ok(), ok, "{name}: {r:?}");
    }
    let r = parse(&seeds()[2].1[2..], 1024).unwrap();
    assert_eq!(r.body, b"abcde");
}

/// Regenerates `seeds/plain_response`.
#[test]
#[ignore = "writes files; run by hand"]
fn write_fuzz_seeds() {
    let dir = fuzz_dir().join("seeds/plain_response");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in seeds() {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}
