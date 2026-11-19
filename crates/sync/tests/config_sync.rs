//! The synced form of the user config (spec 11.5) over the fixtures in
//! `tests/fixtures/config/`: strip then merge gives the original byte for
//! byte; host-only tables and keys (`crabitty_config::placement::HOST_ONLY`)
//! never reach a sealed plaintext (every host-only value, key and comment
//! in the fixtures carries `CANARY-` or `hostonly_`); a merge keeps the
//! remote's synced text and the local host-only lines, and never takes a
//! host-only line from the remote.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crabitty_config::placement::{HOST_ONLY, is_host_only};
use crabitty_sync::{
    SyncKey, blob_id, merge_excluded, open_blob, seal_blob, strip_excluded, try_merge_excluded,
    try_strip_excluded,
};
use toml_edit::{Document, Item, Table, Value};

fn fixtures() -> Vec<(String, String)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config");
    let mut v: Vec<(String, String)> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&p).unwrap(),
            )
        })
        .collect();
    v.sort();
    assert!(v.len() >= 8, "fixtures missing");
    // Line endings and a byte order mark, built here: the repository
    // checks every text file out with LF.
    let full = v.iter().find(|(n, _)| n == "full.toml").unwrap().1.clone();
    v.push(("full-crlf".into(), full.replace('\n', "\r\n")));
    v.push((
        "crlf".into(),
        "\u{feff}# A BOM and CRLF line endings.\r\nfont.size = 12\r\n\r\n[relay]\r\n\
         url = \"https://CANARY-07.example\"\r\n\r\n[window]\r\nopacity = 1.0\r\n"
            .into(),
    ));
    v
}

/// Every key path of a document (tables, values, inline tables).
fn paths(text: &str) -> Vec<String> {
    fn inline(it: &toml_edit::InlineTable, p: &str, out: &mut Vec<String>) {
        for (k, v) in it.iter() {
            let q = format!("{p}.{k}");
            out.push(q.clone());
            if let Value::InlineTable(sub) = v {
                inline(sub, &q, out);
            }
        }
    }
    fn walk(t: &Table, p: &str, out: &mut Vec<String>) {
        for (k, item) in t.iter() {
            let q = if p.is_empty() {
                k.to_owned()
            } else {
                format!("{p}.{k}")
            };
            out.push(q.clone());
            match item {
                Item::Table(sub) => walk(sub, &q, out),
                Item::ArrayOfTables(a) => a.iter().for_each(|s| walk(s, &q, out)),
                Item::Value(Value::InlineTable(it)) => inline(it, &q, out),
                _ => {}
            }
        }
    }
    let doc = Document::parse(text).unwrap();
    let mut out = Vec::new();
    walk(doc.as_table(), "", &mut out);
    out
}

fn canaries(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = text;
    while let Some(i) = rest.find("CANARY-") {
        out.insert(rest[i..i + 9].to_owned());
        rest = &rest[i + 9..];
    }
    out
}

#[test]
fn strip_then_merge_gives_the_original_for_every_fixture() {
    for (name, f) in fixtures() {
        let s = try_strip_excluded(&f).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(merge_excluded(&s, &f), f, "{name}");
        assert_eq!(try_merge_excluded(&s, &f).unwrap(), f, "{name}");
        // The cut text is its own cut (nothing host-only is left).
        assert_eq!(strip_excluded(&s), s, "{name}");
        // A device with no host-only lines takes the synced text as is.
        assert_eq!(merge_excluded(&s, &s), s, "{name}");
    }
}

#[test]
fn host_only_tables_never_reach_a_sealed_plaintext() {
    let k = SyncKey::generate(1).unwrap();
    let id = blob_id(&k, "config");
    let mut seen_canaries = 0;
    for (name, f) in fixtures() {
        seen_canaries += canaries(&f).len();
        let s = strip_excluded(&f);
        let sealed = seal_blob(&k, &id, 1, s.as_bytes()).unwrap();
        let plain = String::from_utf8(open_blob(&k, &id, 1, &sealed).unwrap()).unwrap();
        assert!(
            canaries(&plain).is_empty(),
            "{name}: {:?}",
            canaries(&plain)
        );
        assert!(!plain.contains("hostonly_"), "{name}");
        for p in paths(&plain) {
            assert!(!is_host_only(&p), "{name}: {p} would leave the device");
        }
        // What is not host-only stays.
        for p in paths(&f) {
            let host =
                is_host_only(&p) || HOST_ONLY.iter().any(|h| h.starts_with(&format!("{p}.")));
            if !host {
                assert!(paths(&plain).contains(&p), "{name}: {p} was lost");
            }
        }
    }
    assert!(seen_canaries >= 24, "the fixtures carry their canaries");
}

#[test]
fn expected_cuts() {
    let get = |n: &str| fixtures().into_iter().find(|(f, _)| f == n).unwrap().1;
    assert_eq!(
        strip_excluded(&get("full.toml")),
        "\
# Settings shared by every device.
font.size = 13

[window]
opacity = 0.9 # nearly opaque

[session]
scrollback = 5000
default_mode = \"attach\"

[theme]
dark = \"solarized\"
"
    );
    assert_eq!(
        strip_excluded(&get("dotted.toml")),
        "font.size = 11\n\n[session]\nscrollback = 100\n"
    );
    assert_eq!(
        strip_excluded(&get("crlf")),
        "\u{feff}# A BOM and CRLF line endings.\r\nfont.size = 12\r\n\r\n[window]\r\nopacity = 1.0\r\n"
    );
    assert_eq!(
        strip_excluded(&get("multiline.toml")),
        "[shell]\n# A multi-line string that looks like tables must not confuse the cut.\n\
         motd = \"\"\"\n[sessiond]\nthis is text, not a table\n\"\"\"\nprogram = \"/bin/sh\"\n\n\
         [window]\ntitle = \"x\"\n"
    );
    assert_eq!(strip_excluded(&get("only-host.toml")), "");
    assert_eq!(
        strip_excluded(&get("trailing.toml")),
        "[window]\nopacity = 0.5\n\n"
    );
}

#[test]
fn merges_keep_both_sides_or_keep_the_local_file() {
    let all = fixtures();
    let mut merged = 0;
    for (rn, remote) in &all {
        for (ln, local) in &all {
            let m = merge_excluded(remote, local);
            // Host-only content only ever comes from the local file.
            assert!(
                canaries(&m).is_subset(&canaries(local)),
                "{rn} into {ln}: {:?}",
                canaries(&m)
            );
            match try_merge_excluded(remote, local) {
                Ok(m) => {
                    merged += 1;
                    // Every local host-only canary is kept.
                    assert_eq!(canaries(&m), canaries(local), "{rn} into {ln}");
                    // The remote's synced text is there, in order.
                    let r = strip_excluded(remote);
                    let mut it = strip_excluded(&m)
                        .lines()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                        .into_iter();
                    for line in r.lines() {
                        assert!(it.any(|l| l == line), "{rn} into {ln}: {line:?} lost");
                    }
                }
                Err(_) => assert_eq!(
                    m, *local,
                    "{rn} into {ln}: a refused merge keeps the local file"
                ),
            }
        }
    }
    // Most pairs merge.
    assert!(merged * 10 >= all.len() * all.len() * 8, "{merged}");
}

#[test]
fn files_that_cannot_be_cut_upload_nothing() {
    for bad in [
        "a = ",
        "session = { host = { x = { read_only = true } }, scrollback = 1 }\n",
        "[a]\nb = 1\n[a]\nb = 2\n",
    ] {
        assert!(try_strip_excluded(bad).is_err(), "{bad}");
        assert_eq!(strip_excluded(bad), "");
        assert_eq!(merge_excluded("x = 1\n", bad), bad);
    }
}
