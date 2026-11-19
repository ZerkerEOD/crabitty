//! Hostile archives (spec 2.2, 5.6, 7.6): traversal, links, devices,
//! extension headers, collisions, Windows-invalid names, bombs, corrupt
//! and trailing data; a deterministic mutation run on stable Rust; and the
//! replay of the cargo-fuzz target's seeds and regressions
//! (`fuzz/seeds/archive`, `fuzz/regressions/archive`).

mod common;

use crabitty_plugin_package::archive::{
    ArchiveError, Limits, MANIFEST_NAME, PackEntry, check_component, extract, fuzz_check, gzip,
    pack, raw, scan,
};

const M: &[u8] = b"manifest";

fn gz_tar(entries: &[(&[u8], u8, &[u8])]) -> Vec<u8> {
    gzip(&raw::tar(entries)).unwrap()
}

fn refused(a: &[u8]) -> ArchiveError {
    scan(a, &Limits::default()).expect_err("must be refused")
}

#[test]
fn path_traversal_and_absolute_paths() {
    for name in [
        &b"../evil"[..],
        b"a/../../evil",
        b"./../evil",
        b"/etc/passwd",
        b"a/./b",
        b"a//b",
        b"a\\..\\b",
        b"C:/x",
        b"..",
        b"a/..",
        b".hidden",
        b"dir/.git/config",
        b"a\x1bb",
        b"caf\xc3\xa9",
        b"\xff\xfe",
    ] {
        let a = gz_tar(&[(b"plugin.toml", b'0', M), (name, b'0', b"x")]);
        let e = refused(&a);
        assert!(
            matches!(e, ArchiveError::Entry { .. }),
            "{:?} -> {e}",
            String::from_utf8_lossy(name)
        );
    }
}

#[test]
fn links_devices_and_extension_headers() {
    for (t, word) in [
        (b'1', "hard link"),
        (b'2', "symbolic link"),
        (b'3', "device"),
        (b'4', "device"),
        (b'6', "FIFO"),
        (b'7', "unsupported"),
        (b'x', "pax"),
        (b'g', "pax"),
        (b'L', "GNU"),
        (b'K', "GNU"),
        (b'S', "unsupported"),
    ] {
        let a = gz_tar(&[(b"plugin.toml", b'0', M), (b"link", t, b"")]);
        let e = refused(&a).to_string();
        assert!(e.contains(word), "{} -> {e}", t as char);
    }
}

#[test]
fn duplicates_and_collisions() {
    for entries in [
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"a", b'0', b"1"),
            (b"a", b'0', b"2"),
        ],
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"a", b'0', b"1"),
            (b"A", b'0', b"2"),
        ],
        vec![(&b"plugin.toml"[..], b'0', M), (b"Plugin.toml", b'0', b"2")],
        vec![(&b"plugin.toml"[..], b'0', M), (b"plugin.toml", b'0', M)],
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"a", b'0', b"1"),
            (b"a/b", b'0', b"2"),
        ],
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"a/b", b'0', b"1"),
            (b"a", b'0', b"2"),
        ],
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"d/", b'5', b""),
            (b"D/x", b'0', b"2"),
        ],
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"d/", b'5', b""),
            (b"d/", b'5', b""),
        ],
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"d/x", b'0', b""),
            (b"d/X", b'0', b""),
        ],
        vec![
            (&b"plugin.toml"[..], b'0', M),
            (b"./a", b'0', b""),
            (b"a", b'0', b""),
        ],
    ] {
        let a = gz_tar(&entries);
        let e = refused(&a);
        assert!(matches!(e, ArchiveError::Entry { .. }), "{e}");
    }
    // An implicit directory later listed explicitly is fine.
    let a = gz_tar(&[
        (b"plugin.toml", b'0', M),
        (b"d/x", b'0', b""),
        (b"d/", b'5', b""),
    ]);
    assert!(scan(&a, &Limits::default()).is_ok());
}

#[test]
fn windows_invalid_names() {
    for name in [
        &b"CON"[..],
        b"aux.txt",
        b"lib/nul.wasm",
        b"COM1",
        b"lpt9.log",
        b"x.",
        b"a:b",
        b"a*b",
        b"a?b",
        b"a|b",
        b"a<b",
        b"a\"b",
        b"trailing ",
    ] {
        let a = gz_tar(&[(b"plugin.toml", b'0', M), (name, b'0', b"x")]);
        assert!(
            matches!(refused(&a), ArchiveError::Entry { .. }),
            "{}",
            String::from_utf8_lossy(name)
        );
    }
    assert!(check_component("console.txt").is_ok());
}

#[test]
fn bombs_and_limits() {
    // Highly compressible: 32 MiB of zeros in one entry -> ratio limit.
    let zeros = vec![0u8; 32 << 20];
    let a = gz_tar(&[(b"plugin.toml", b'0', M), (b"zeros", b'0', &zeros)]);
    assert!(a.len() < 64 << 10, "compressed to {}", a.len());
    assert!(matches!(refused(&a), ArchiveError::Limit(m) if m.contains("ratio")));

    let small = |f: fn(&mut Limits)| {
        let mut l = Limits::default();
        f(&mut l);
        l
    };
    let data = vec![7u8; 10_000];
    let a = gz_tar(&[(b"plugin.toml", b'0', M), (b"big", b'0', &data)]);
    let e = scan(&a, &small(|l| l.max_entry = 9_999)).unwrap_err();
    assert!(matches!(e, ArchiveError::Limit(_)), "{e}");
    let e = scan(&a, &small(|l| l.max_unpacked = 8_000)).unwrap_err();
    assert!(matches!(e, ArchiveError::Limit(_)), "{e}");
    let e = scan(&a, &small(|l| l.max_archive = 10)).unwrap_err();
    assert!(matches!(e, ArchiveError::Limit(_)), "{e}");
    let e = scan(
        &a,
        &small(|l| {
            l.ratio_floor = 0;
            l.max_ratio = 1;
        }),
    )
    .unwrap_err();
    assert!(matches!(e, ArchiveError::Limit(_)), "{e}");

    // Entry count.
    let names: Vec<String> = (0..20).map(|i| format!("f{i}")).collect();
    let mut entries: Vec<(&[u8], u8, &[u8])> = vec![(b"plugin.toml", b'0', M)];
    entries.extend(names.iter().map(|n| (n.as_bytes(), b'0', &b""[..])));
    let e = scan(&gz_tar(&entries), &small(|l| l.max_entries = 10)).unwrap_err();
    assert!(matches!(e, ArchiveError::Limit(_)), "{e}");

    // Depth and length.
    let deep = vec!["d"; 17].join("/");
    let a = gz_tar(&[(b"plugin.toml", b'0', M), (deep.as_bytes(), b'0', b"")]);
    assert!(refused(&a).to_string().contains("deeper"));
    let e = pack(&[PackEntry {
        path: format!("{}/{}", "a".repeat(200), "b".repeat(80)),
        data: vec![],
        executable: false,
    }])
    .unwrap_err();
    assert!(e.to_string().contains("longer than 256"), "{e}");

    // An oversized manifest.
    let big = vec![b'#'; 65 * 1024];
    let a = gz_tar(&[(b"plugin.toml", b'0', &big)]);
    assert!(matches!(refused(&a), ArchiveError::Limit(_)));
}

#[test]
fn corrupt_and_trailing_data() {
    let good = common::package("dev.example.x", "1.0.0", &[]);
    assert!(scan(&good, &Limits::default()).is_ok());
    // Not gzip.
    assert!(matches!(refused(b"PK\x03\x04"), ArchiveError::Corrupt(_)));
    assert!(matches!(refused(b""), ArchiveError::Corrupt(_)));
    // Truncated at every tenth of its length.
    for i in 1..10 {
        let cut = &good[..good.len() * i / 10];
        assert!(scan(cut, &Limits::default()).is_err());
    }
    // Bytes after the gzip member, and a second member.
    let mut t = good.clone();
    t.extend_from_slice(b"junk");
    assert!(
        refused(&t)
            .to_string()
            .contains("after the compressed stream")
    );
    let mut t = good.clone();
    t.extend_from_slice(&gzip(b"more").unwrap());
    assert!(
        refused(&t)
            .to_string()
            .contains("after the compressed stream")
    );
    // Data after the end-of-archive marker inside the tar stream.
    let mut tar = raw::tar(&[(b"plugin.toml", b'0', M)]);
    tar.extend_from_slice(&raw::header(b"hidden", b'0', 1, 0o644, false));
    assert!(
        refused(&gzip(&tar).unwrap())
            .to_string()
            .contains("after the end")
    );
    // No end marker.
    let mut tar = raw::tar(&[(b"plugin.toml", b'0', M)]);
    tar.truncate(tar.len() - 1024);
    assert!(
        refused(&gzip(&tar).unwrap())
            .to_string()
            .contains("end-of-archive")
    );
    // Bad checksum.
    let mut tar = raw::header(b"plugin.toml", b'0', 0, 0o644, true).to_vec();
    tar.extend(std::iter::repeat_n(0u8, 1024));
    assert!(
        refused(&gzip(&tar).unwrap())
            .to_string()
            .contains("checksum")
    );
    // Missing manifest.
    let a = gz_tar(&[(b"x", b'0', b"")]);
    assert!(matches!(refused(&a), ArchiveError::Missing(_)));
    // Old (pre-POSIX) tar header.
    let mut h = raw::header(b"plugin.toml", b'0', 0, 0o644, false);
    h[257..265].fill(0);
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    let mut tar = h.to_vec();
    tar.extend(std::iter::repeat_n(0u8, 1024));
    assert!(refused(&gzip(&tar).unwrap()).to_string().contains("ustar"));
}

#[test]
fn standard_tool_shapes_are_accepted() {
    // `./` prefixes and a root `./` entry, GNU magic, explicit
    // directories, executable bits.
    let mut tar = Vec::new();
    tar.extend_from_slice(&raw::header(b"./", b'5', 0, 0o755, false));
    let mut h = raw::header(b"./plugin.toml", b'0', M.len() as u64, 0o644, false);
    h[257..265].copy_from_slice(b"ustar  \0");
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    tar.extend_from_slice(&h);
    tar.extend_from_slice(M);
    tar.extend(std::iter::repeat_n(0u8, 512 - M.len()));
    tar.extend_from_slice(&raw::header(b"./bin/", b'5', 0, 0o755, false));
    tar.extend_from_slice(&raw::header(b"./bin/svc", b'0', 2, 0o755, false));
    tar.extend_from_slice(b"#!");
    tar.extend(std::iter::repeat_n(0u8, 510));
    tar.extend(std::iter::repeat_n(0u8, 10240 - tar.len() % 10240));
    let s = scan(&gzip(&tar).unwrap(), &Limits::default()).unwrap();
    assert_eq!(s.manifest, M);
    assert!(s.file("bin/svc").unwrap().executable);
    assert!(!s.file(MANIFEST_NAME).unwrap().executable);
    assert_eq!(s.dirs, vec!["bin".to_owned()]);
}

#[test]
fn extract_writes_exactly_the_scan() {
    let dir = common::TempDir::new("extract");
    let a = common::package("dev.example.x", "1.0.0", &["ui.notify"]);
    let s = scan(&a, &Limits::default()).unwrap();
    extract(&a, &Limits::default(), &s, dir.path()).unwrap();
    assert_eq!(
        common::tree(dir.path()),
        vec!["assets/", "assets/readme.txt", "plugin.toml", "plugin.wasm"]
    );
    let meta = std::fs::metadata(dir.path().join("plugin.wasm")).unwrap();
    assert!(meta.permissions().readonly());
    // Another archive's scan does not match.
    let other = common::package("dev.example.x", "1.0.1", &[]);
    let dir2 = common::TempDir::new("extract2");
    assert!(extract(&other, &Limits::default(), &s, dir2.path()).is_err());
}

/// xorshift64*, as in the hostile-manifest test.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn seed_tars() -> Vec<Vec<u8>> {
    let manifest = common::manifest("dev.example.seed", "1.0.0", &["ui.notify"]);
    vec![
        raw::tar(&[
            (b"plugin.toml", b'0', manifest.as_bytes()),
            (b"plugin.wasm", b'0', b"\0asm\x01\0\0\0"),
            (b"lib/", b'5', b""),
            (b"lib/data.bin", b'0', &[1u8; 700]),
        ]),
        raw::tar(&[
            (b"./", b'5', b""),
            (b"./plugin.toml", b'0', manifest.as_bytes()),
            (b"./bin/svc", b'0', b"#!/bin/sh\n"),
        ]),
    ]
}

/// Mutates one input: byte flips, interesting header values, truncation,
/// duplicated blocks, insertions.
fn mutate(rng: &mut Rng, input: &[u8]) -> Vec<u8> {
    let mut v = input.to_vec();
    for _ in 0..=rng.below(4) {
        if v.is_empty() {
            v.push(0);
        }
        let i = rng.below(v.len());
        match rng.below(9) {
            0 => v[i] ^= 1 << rng.below(8),
            1 => v[i] = [0, b'/', b'.', b'\\', b'5', b'2', b'x', b'7', 0xff][rng.below(9)],
            2 => v.truncate(i),
            3 => {
                let n = rng.below(16).min(v.len() - i);
                v.drain(i..i + n);
            }
            4 => {
                // Overwrite a header field with an extreme number.
                let at = (i / 512) * 512 + [100, 124, 148, 156, 257, 345][rng.below(6)];
                let s = ["77777777777\0", "\u{80}\u{80}\u{80}", "        ", "0"][rng.below(4)];
                for (k, b) in s.bytes().enumerate() {
                    if at + k < v.len() {
                        v[at + k] = b;
                    }
                }
            }
            5 => {
                // Duplicate a 512-byte block.
                let start = (i / 512) * 512;
                let end = (start + 512).min(v.len());
                let block = v[start..end].to_vec();
                v.splice(start..start, block);
            }
            6 => v.insert(i, rng.next() as u8),
            7 => {
                let names: [&[u8]; 6] = [b"../x", b"/abs", b"CON", b"a/./b", b".h", b"PLUGIN.TOML"];
                let n = names[rng.below(names.len())];
                let at = (i / 512) * 512;
                for (k, b) in n.iter().chain(std::iter::once(&0u8)).enumerate() {
                    if at + k < v.len() {
                        v[at + k] = *b;
                    }
                }
            }
            _ => {
                let j = rng.below(v.len());
                v.swap(i, j);
            }
        }
    }
    v
}

#[test]
fn mutation_run_never_panics() {
    let limits = Limits {
        max_archive: 1 << 20,
        max_unpacked: 4 << 20,
        max_entry: 1 << 20,
        max_entries: 256,
        ..Limits::default()
    };
    let seeds = seed_tars();
    let packages: Vec<Vec<u8>> = seeds.iter().map(|t| gzip(t).unwrap()).collect();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut accepted, mut rejected) = (0, 0);
    for round in 0..20_000 {
        let k = round % seeds.len();
        // Most mutations go into the tar stream (then compressed), some
        // into the compressed bytes.
        let input = if round % 4 == 3 {
            mutate(&mut rng, &packages[k])
        } else {
            gzip(&mutate(&mut rng, &seeds[k])).unwrap()
        };
        match scan(&input, &limits) {
            Ok(s) => {
                accepted += 1;
                for f in &s.files {
                    assert!(
                        f.path.split('/').all(|c| check_component(c).is_ok()),
                        "{}",
                        f.path
                    );
                }
                assert!(s.file(MANIFEST_NAME).is_some());
            }
            Err(_) => rejected += 1,
        }
    }
    assert!(
        accepted > 100 && rejected > 1000,
        "{accepted} accepted, {rejected} rejected"
    );
}

/// Regenerates the fuzz seeds: `cargo test -p <this crate> --test
/// archive_hostile -- --ignored write_fuzz_seeds`.
#[test]
#[ignore = "writes the committed fuzz seeds"]
fn write_fuzz_seeds() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/archive");
    std::fs::create_dir_all(&dir).unwrap();
    for (i, t) in seed_tars().iter().enumerate() {
        std::fs::write(dir.join(format!("tar-{i}")), t).unwrap();
        std::fs::write(dir.join(format!("package-{i}")), gzip(t).unwrap()).unwrap();
    }
    std::fs::write(
        dir.join("packed"),
        common::package(
            "dev.example.seed",
            "1.2.3",
            &["ui.notify", "net:https://example.com/*"],
        ),
    )
    .unwrap();
}

#[test]
fn fuzz_corpus_replays() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    let mut n = 0;
    for sub in ["seeds/archive", "regressions/archive"] {
        let Ok(rd) = std::fs::read_dir(root.join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let data = std::fs::read(e.path()).unwrap();
            fuzz_check(&data);
            n += 1;
        }
    }
    assert!(n > 0, "no seeds found under {}", root.display());
}
