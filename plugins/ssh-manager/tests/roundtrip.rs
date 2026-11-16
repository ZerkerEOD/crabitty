//! Owner spec 11: "parse then write must be byte-identical for unmodified
//! files". The committed corpus, then generated variants (CRLF, no final
//! newline, BOM, non-UTF-8 bytes, NUL, very long lines) and a mutation run.

use hermitty_plugin_ssh_manager::config::Document;

fn roundtrip(bytes: &[u8]) {
    let d = Document::parse(bytes).expect("within the size limit");
    assert_eq!(d.write(), bytes);
}

#[test]
fn corpus_is_byte_identical() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ssh-config-corpus");
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let bytes = std::fs::read(e.unwrap().path()).unwrap();
        roundtrip(&bytes);
        let crlf: Vec<u8> = bytes
            .iter()
            .flat_map(|&b| {
                if b == b'\n' {
                    vec![b'\r', b'\n']
                } else {
                    vec![b]
                }
            })
            .collect();
        roundtrip(&crlf);
        roundtrip(bytes.strip_suffix(b"\n").unwrap_or(&bytes));
        n += 1;
    }
    assert!(n > 0);
}

#[test]
fn odd_inputs_are_byte_identical() {
    for input in [
        &b""[..],
        b"\n",
        b"\r\n\r\n",
        b"\xef\xbb\xbfHost a\n",
        b"\xff\xfeH\x00o\x00s\x00t\x00",
        b"Host a\x00b\n",
        b"Host \xc3\x28\n",
        b"   \t\n#\n=\n= x\nHost",
    ] {
        roundtrip(input);
    }
    roundtrip(format!("Host {}\n", "x".repeat(100_000)).as_bytes());
}

#[test]
fn mutations_are_byte_identical() {
    let seed = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/ssh-config-corpus/typical.conf"),
    )
    .unwrap();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..5_000 {
        let mut v = seed.clone();
        for _ in 0..4 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let i = (x as usize) % v.len();
            v[i] = (x >> 32) as u8;
        }
        roundtrip(&v);
    }
}
