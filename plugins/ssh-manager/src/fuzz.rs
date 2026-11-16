//! The hostile-input body (plugins spec 14.2: the `ssh_config` parser is
//! fuzzed), shared by the stable mutation test (`tests/hostile.rs`) and the
//! cargo-fuzz target (`fuzz/fuzz_targets/ssh_config.rs`). The first byte
//! selects what the rest feeds; every path must return without panicking
//! and keep the invariants asserted here.

use crate::config::{Document, Kind};

/// Runs one input.
pub fn input(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    match sel % 6 {
        0 => config(rest),
        1 => {
            let d = crate::classify::classify(rest);
            let _ = d.report("host");
            let _ = d.notice("host");
        }
        2 => {
            for line in String::from_utf8_lossy(rest).lines().take(1000) {
                if let Some(e) = crate::known_hosts::parse_line(line) {
                    assert!(e.fingerprint().starts_with("SHA256:"));
                }
            }
            let _ = crate::known_hosts::entry_at(rest, 3);
            if let Some(b) = crate::known_hosts::base64_decode(&String::from_utf8_lossy(rest)) {
                assert_eq!(
                    crate::known_hosts::base64_decode(&crate::known_hosts::base64_encode(&b)),
                    Some(b)
                );
            }
        }
        3 => {
            let _ = crate::effective::parse(rest);
            let _ = crate::keys::parse_identities(rest);
            let _ = crate::keys::Version::parse(&String::from_utf8_lossy(rest));
            let _ = crate::platform::parse_wsl_list(rest);
            let _ = crate::meta::Meta::parse(rest);
        }
        4 => graph(rest),
        _ => {
            let mid = rest.len() / 2;
            let _ = crate::diff::unified("x", &rest[..mid], &rest[mid..]);
        }
    }
}

/// Parse, round trip, and edit a document; lines outside an edited block
/// keep their bytes.
pub fn config(bytes: &[u8]) {
    let Ok(doc) = Document::parse(bytes) else {
        assert!(
            bytes.len() > crate::config::MAX_BYTES
                || bytes.iter().filter(|&&b| b == b'\n').count() >= crate::config::MAX_LINES
        );
        return;
    };
    assert_eq!(doc.write(), bytes, "round trip");
    let blocks = doc.blocks();
    let v = |s: &str| vec![vec![s.to_owned()]];
    for b in blocks.iter().take(8) {
        let mut d = doc.clone();
        if d.set_option(b.header, "HostName", &v("example.test"))
            .is_ok()
        {
            let out = d.write();
            // Lines before the block and after it are untouched (a BOM
            // stays at the start of the file, wherever the first line is).
            let nobom = |r: &[u8]| r.strip_prefix(crate::config::BOM).unwrap_or(r).to_vec();
            let start = b.header.unwrap_or(0);
            for i in 0..start {
                assert_eq!(
                    nobom(&d.lines[i].raw),
                    nobom(&doc.lines[i].raw),
                    "line {i} before the block"
                );
            }
            let tail = doc.lines.len() - b.end;
            for k in 0..tail {
                assert_eq!(
                    nobom(&d.lines[d.lines.len() - 1 - k].raw),
                    nobom(&doc.lines[doc.lines.len() - 1 - k].raw),
                    "line after the block"
                );
            }
            assert_eq!(d.has_bom(), doc.has_bom());
            let re = Document::parse(&out).expect("an edited file stays in bounds");
            assert_eq!(re.write(), out);
            let nb = re.blocks().into_iter().find(|x| x.header == b.header);
            if let Some(nb) = nb {
                assert!(
                    re.options_in(&nb, "hostname")
                        .iter()
                        .any(|(_, a)| a == &["example.test".to_owned()]),
                    "the value is there after the edit: {:?} -> {:?}",
                    String::from_utf8_lossy(bytes),
                    String::from_utf8_lossy(&out)
                );
            }
        }
        if let Some(h) = b.header {
            let mut d = doc.clone();
            if d.remove_block(h).is_ok() {
                let out = d.write();
                assert_eq!(Document::parse(&out).map(|x| x.write()).ok(), Some(out));
            }
            if matches!(doc.lines[h].kind, Kind::Host(_)) {
                let mut d = doc.clone();
                let _ = d.set_host_patterns(h, &["renamed".to_owned()]);
                let _ = d.write();
            }
        }
    }
    let mut d = doc.clone();
    let at = d.top_insert_point();
    d.insert_line(at, "Include ~/.ssh/config.d/x.conf");
    let _ = d.append_host(
        &["new".to_owned()],
        &[("User".to_owned(), vec!["u".to_owned()])],
    );
    let out = d.write();
    if let Ok(re) = Document::parse(&out) {
        assert_eq!(re.write(), out);
    }
    for l in &doc.lines {
        let _ = l.value();
    }
}

/// Builds a file system from the input (`\0` separates files: the first
/// is `~/.ssh/config`, the others `~/.ssh/f<n>` and `~/.ssh/d/f<n>`) and
/// resolves the include graph and the inventory.
pub fn graph(bytes: &[u8]) {
    let mut h = crate::fake::FakeHost::new(&["fs.read:~/.ssh/config,~/.ssh/*,~/.ssh/d/*"]);
    for (i, part) in bytes.split(|&b| b == 0).take(40).enumerate() {
        let name = match i {
            0 => "~/.ssh/config".to_owned(),
            n if n % 2 == 0 => format!("~/.ssh/d/f{n}"),
            n => format!("~/.ssh/f{n}"),
        };
        h.file(&name, part);
    }
    let grants = h.grants.clone();
    let g = crate::include::resolve(
        &mut h,
        &grants,
        &crate::include::Options {
            main: "~/.ssh/config".into(),
            base: "~/.ssh".into(),
            known: vec!["~/.ssh/d/f2".into()],
        },
    );
    assert!(g.files.len() <= crate::include::MAX_FILES);
    for f in &g.files {
        assert!(f.depth <= crate::include::MAX_DEPTH);
    }
    let inv = crate::hosts::inventory(&g);
    for e in &inv {
        assert!(crate::alias::validate(&e.alias).is_ok());
    }
    let _ = g.command_directives();
    for p in &g.problems {
        let _ = p.describe();
    }
    // Nothing outside the grants was asked for, except absolute paths,
    // which only the broker can decide (it refuses them here).
    for (_, p) in &h.accesses {
        let absolute = p.starts_with('/') || p.starts_with('\\') || p.get(1..2) == Some(":");
        assert!(p.starts_with("~/.ssh/") || p == "~/.ssh" || absolute, "{p}");
    }
    assert!(inv.len() <= crate::hosts::MAX_ENTRIES);
}
