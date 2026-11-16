//! Owner spec 11: "parse then write must be byte-identical for unmodified
//! files". The committed corpus (real-world-style samples written for
//! this project: comments in odd places, `Match exec`, tabs, CRLF, a UTF-8
//! BOM, `Host` patterns and negation, Windows and WSL files), generated
//! variants (CRLF, no final newline, UTF-16, NUL, very long lines), and a
//! mutation run. Then the editor: every edit keeps the bytes of every
//! line it does not change.

use hermitty_plugin_ssh_manager::config::{Document, Kind};

fn roundtrip(bytes: &[u8]) {
    let d = Document::parse(bytes).expect("within the size limit");
    assert_eq!(d.write(), bytes);
}

fn corpus() -> Vec<(String, Vec<u8>)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ssh-config-corpus");
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "conf"))
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&p).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

fn to_crlf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' && (i == 0 || bytes[i - 1] != b'\r') {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

#[test]
fn corpus_is_byte_identical() {
    let c = corpus();
    assert!(c.len() >= 9, "corpus missing");
    for (name, bytes) in &c {
        roundtrip(bytes);
        roundtrip(&to_crlf(bytes));
        roundtrip(bytes.strip_suffix(b"\n").unwrap_or(bytes));
        // UTF-16 (ADR 0104: detected, kept as it is).
        let mut utf16 = vec![0xff, 0xfe];
        for u in String::from_utf8_lossy(bytes).encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert!(Document::looks_utf16(&utf16), "{name}");
        roundtrip(&utf16);
    }
}

#[test]
fn corpus_is_understood() {
    let c: std::collections::BTreeMap<String, Vec<u8>> = corpus().into_iter().collect();
    let doc = |n: &str| Document::parse(&c[n]).unwrap();
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();

    let d = doc("odd-comments.conf");
    assert_eq!(d.hosts()[0], s(&["jump"]));
    assert_eq!(d.hosts()[1], s(&["quoted alias", "single quoted"]));
    assert_eq!(d.hosts()[2], s(&["equals-host"]));
    let opt = |d: &Document, k: &str| {
        d.lines
            .iter()
            .find_map(|l| match &l.kind {
                Kind::Option { keyword, args } if keyword == k => Some(args.clone()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(
        opt(&d, "identityfile"),
        s(&["~/.ssh/keys/with space/id_ed25519"])
    );
    assert_eq!(opt(&d, "remotecommand"), s(&["echo", "#not a comment"]));
    assert_eq!(opt(&d, "port"), s(&["2022"]));
    assert!(matches!(d.lines.last().unwrap().kind, Kind::Comment));

    let d = doc("match-exec.conf");
    let matches: Vec<_> = d
        .lines
        .iter()
        .filter(|l| matches!(l.kind, Kind::Match(_)))
        .collect();
    assert_eq!(matches.len(), 6);
    assert_eq!(
        matches[0].kind,
        Kind::Match(s(&["host", "*.corp", "exec", "nc -z -w1 vpn.corp 443"]))
    );

    let d = doc("patterns.conf");
    assert_eq!(
        d.hosts()[0],
        s(&["*.prod.example.com", "!legacy.prod.example.com"])
    );

    let d = doc("windows.conf");
    assert_eq!(
        opt(&d, "identityfile"),
        s(&[r"C:\Users\me\.ssh\id_ed25519"])
    );
    assert_eq!(opt(&d, "user"), s(&[r"CORP\admin"]));

    let d = doc("bom.conf");
    assert!(d.has_bom());
    assert_eq!(d.hosts()[0], s(&["bom-first"]));

    let d = doc("crlf-mixed.conf");
    assert_eq!(d.hosts(), vec![s(&["crlf"]), s(&["mixed"])]);
    assert_eq!(d.eol(), "\r\n");

    let d = doc("utf8-names.conf");
    assert_eq!(d.hosts()[0], s(&["café"]));
}

#[test]
fn odd_inputs_are_byte_identical() {
    for input in [
        &b""[..],
        b"\n",
        b"\r\n\r\n",
        b"\r",
        b"\xef\xbb\xbfHost a\n",
        b"\xef\xbb\xbf",
        b"\xff\xfeH\x00o\x00s\x00t\x00",
        b"\xfe\xff\x00H\x00o",
        b"Host a\x00b\n",
        b"Host \xc3\x28\n",
        b"   \t\n#\n=\n= x\nHost",
        b"Host \"unterminated\n  User x\n",
        b"Host a\\\n",
        b"Host 'a\" b'\n",
    ] {
        roundtrip(input);
    }
    roundtrip(format!("Host {}\n", "x".repeat(100_000)).as_bytes());
    roundtrip(format!("Host {}\n", "a ".repeat(10_000)).as_bytes());
    // Over the limits: refused, never a panic.
    assert!(
        Document::parse(&vec![
            b'a';
            hermitty_plugin_ssh_manager::config::MAX_BYTES + 1
        ])
        .is_err()
    );
    assert!(
        Document::parse(&vec![
            b'\n';
            hermitty_plugin_ssh_manager::config::MAX_LINES + 1
        ])
        .is_err()
    );
    // Too many arguments: kept, not understood.
    let d = Document::parse(format!("Host {}\n", "a ".repeat(5000)).as_bytes()).unwrap();
    assert_eq!(d.lines[0].kind, Kind::Other);
}

#[test]
fn mutations_are_byte_identical() {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut n = 0;
    for (_, seed) in corpus() {
        for _ in 0..2_000 {
            let mut v = seed.clone();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let i = (x as usize) % v.len().max(1);
                if !v.is_empty() {
                    v[i] = (x >> 32) as u8;
                }
            }
            roundtrip(&v);
            n += 1;
        }
    }
    assert!(n >= 18_000);
}

/// Edits on every block of every corpus file (and its CRLF variant) keep
/// the bytes of every line outside the block (the body is
/// `hermitty_plugin_ssh_manager::fuzz::config`, which asserts it).
#[test]
fn edits_preserve_untouched_bytes() {
    for (_, bytes) in corpus() {
        hermitty_plugin_ssh_manager::fuzz::config(&bytes);
        hermitty_plugin_ssh_manager::fuzz::config(&to_crlf(&bytes));
    }
}

#[test]
fn edits_on_a_real_world_file() {
    let c: std::collections::BTreeMap<String, Vec<u8>> = corpus().into_iter().collect();
    let src = &c["odd-comments.conf"];
    let mut d = Document::parse(src).unwrap();
    let b = d.find_host("jump").unwrap();
    d.set_option(b.header, "User", &[vec!["root".into()]])
        .unwrap();
    d.set_option(b.header, "HostName", &[vec!["jump2.example.org".into()]])
        .unwrap();
    let out = String::from_utf8(d.write()).unwrap();
    let before = String::from_utf8(src.clone()).unwrap();
    let changed: Vec<(&str, &str)> = before
        .lines()
        .zip(out.lines())
        .filter(|(a, b)| a != b)
        .collect();
    assert_eq!(
        changed,
        [
            (
                "\tHostName jump.example.org\t# tab before the comment",
                "\tHostName jump2.example.org\t# tab before the comment"
            ),
            ("User    ops", "User    root"),
        ]
    );
    assert_eq!(before.lines().count(), out.lines().count());
    // The quoted host: set a value that needs quotes.
    let mut d = Document::parse(src).unwrap();
    let b = d.find_host("quoted alias").unwrap();
    d.set_option(b.header, "IdentityFile", &[vec!["~/.ssh/other key".into()]])
        .unwrap();
    let out = String::from_utf8(d.write()).unwrap();
    assert!(out.contains("    IdentityFile \"~/.ssh/other key\"   # quoted path\n"));
    // A CRLF file gets CRLF lines.
    let mut d = Document::parse(&c["crlf-mixed.conf"]).unwrap();
    let b = d.find_host("crlf").unwrap();
    d.set_option(b.header, "Port", &[vec!["2200".into()]])
        .unwrap();
    assert!(
        String::from_utf8(d.write())
            .unwrap()
            .starts_with("Host crlf\r\n\tHostName crlf.example\r\n\tPort 2200\r\n\r\n")
    );
    // A Windows path round-trips through the editor.
    let mut d = Document::parse(b"Host w\n").unwrap();
    d.set_option(
        Some(0),
        "IdentityFile",
        &[vec![r"C:\Users\me\.ssh\id".into()]],
    )
    .unwrap();
    let re = Document::parse(&d.write()).unwrap();
    assert_eq!(
        re.lines[1].kind,
        Kind::Option {
            keyword: "identityfile".into(),
            args: vec![r"C:\Users\me\.ssh\id".into()]
        }
    );
}
