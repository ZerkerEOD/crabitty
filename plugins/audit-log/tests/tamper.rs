//! Chain and checkpoint properties, and every tamper kind of FORMAT.md
//! section 5 with its reported position; also what is *not* detectable
//! (section 5.1), asserted so the limits stay as documented.

mod common;

use common::*;
use crabitty_plugin_audit_log::chain::{self, GENESIS, Signer};
use crabitty_plugin_audit_log::record::{self, Record};
use crabitty_plugin_audit_log::verify::{BreakKind, Mode, Options, verify_segments};

fn kind(r: &crabitty_plugin_audit_log::verify::Report) -> Option<BreakKind> {
    r.broken.as_ref().map(|b| b.kind)
}

fn one_segment(n: u64) -> Vec<(String, Vec<u8>)> {
    let (store, _) = build(n, crabitty_plugin_audit_log::log::LogConfig::default());
    let s = segs(&store);
    assert_eq!(s.len(), 1);
    s
}

#[test]
fn a_sealed_log_verifies_and_reports_its_shape() {
    let s = one_segment(100);
    let r = check(&s, &Options::default());
    assert!(r.ok(), "{r}");
    assert!(r.sealed);
    assert_eq!(r.unsigned_tail, 0);
    assert_eq!(r.first_seq, Some(0));
    assert_eq!(r.key, Some(signer().public_hex()));
    // 100 commands, a header and the checkpoints (every 256 records or
    // 30 s; end_batch every 9 records, so none periodic here) and the
    // shutdown.
    assert!(r.records >= 102, "{r}");
    assert!(r.signed >= 2);
    let with_key = Options {
        expected_key: Some(signer().public()),
        ..Options::default()
    };
    assert!(check(&s, &with_key).ok());
}

#[test]
fn every_single_byte_change_of_a_sealed_log_is_detected() {
    let s = one_segment(60);
    let data = &s[0].1;
    // The verifier is given the anchor (the shutdown checkpoint, as the
    // plugin keeps it in the keychain): without it, a change that turns
    // the last record into a record of an unknown kind is reported only as
    // "not sealed" (FORMAT.md 5.1: the last record when not signed).
    let last = lines(data).pop().unwrap();
    let opts = Options {
        anchor: Some((record::parse_line(&last).unwrap().seq, chain::hash(&last))),
        ..Options::default()
    };
    let mut renamed = data.clone();
    let at =
        renamed.len() - last.len() + String::from_utf8_lossy(&last).find("checkpoint").unwrap();
    renamed[at] = b'C';
    let r = check(&[(s[0].0.clone(), renamed.clone())], &Options::default());
    assert!(
        r.ok() && !r.sealed && r.unknown_kinds == 1 && r.unsigned_tail > 0,
        "{r}"
    );
    assert!(!check(&[(s[0].0.clone(), renamed)], &opts).ok());
    let mut rng = Rng(0xfeed_beef);
    let mut kinds = std::collections::BTreeMap::new();
    for _ in 0..1500 {
        let i = rng.below(data.len());
        let mut d = data.clone();
        let mut b = rng.next() as u8;
        if b == d[i] {
            b ^= 1;
        }
        d[i] = b;
        let r = check(&[(s[0].0.clone(), d)], &opts);
        let k = kind(&r).unwrap_or_else(|| {
            panic!(
                "byte {i} of {} changed to {b:#x}, not detected: {:?}",
                data.len(),
                String::from_utf8_lossy(&data[i.saturating_sub(60)..(i + 20).min(data.len())])
            )
        });
        *kinds.entry(k.name()).or_insert(0) += 1;
    }
    println!("detected as: {kinds:?}");
}

#[test]
fn modified_record_is_reported_at_the_next_record() {
    let s = one_segment(20);
    let mut ls = lines(&s[0].1);
    // Line 6 (seq 5) is a command; change its exit status.
    let l5 = String::from_utf8(ls[5].clone()).unwrap();
    assert!(l5.contains("\"kind\":\"command\""));
    let edited = l5.replacen("\"exit\":", "\"exit\":1", 1);
    ls[5] = edited.into_bytes();
    let r = check(&[(s[0].0.clone(), join(&ls))], &Options::default());
    let b = r.broken.unwrap();
    assert_eq!(
        (b.kind, b.line, b.seq),
        (BreakKind::Tampered, 7, Some(6)),
        "{b:?}"
    );
}

#[test]
fn a_record_re_hashed_into_the_chain_still_breaks_the_next_signature() {
    // An editor who also fixes every later `prev` changes the bytes the
    // next signature covers.
    let s = one_segment(20);
    let mut ls = lines(&s[0].1);
    let mut prev = chain::GENESIS;
    for (i, l) in ls.iter_mut().enumerate() {
        let mut r: Record = record::parse_line(l).unwrap();
        if i == 5 {
            r.fields.iter_mut().find(|(n, _)| n == "command").unwrap().1 =
                record::Val::S("innocent".into());
        }
        if i > 0 {
            r.prev = prev;
        }
        let line = if record::is_signed(&r.kind) {
            // Keep the old signature: the attacker has no key.
            let old = String::from_utf8(l.clone()).unwrap();
            let sig = &old[old.len() - 131..];
            let last = r.fields.len() - 1;
            r.fields[last].1 = record::Val::Null;
            let fresh = r.to_line();
            format!("{}{sig}", &fresh[..fresh.len() - 5])
        } else {
            r.to_line()
        };
        prev = chain::hash(line.as_bytes());
        *l = line.into_bytes();
    }
    let r = check(&[(s[0].0.clone(), join(&ls))], &Options::default());
    assert_eq!(kind(&r), Some(BreakKind::BadSignature), "{r}");
}

#[test]
fn removed_reordered_and_duplicated_records() {
    let s = one_segment(20);
    let base = lines(&s[0].1);
    let name = s[0].0.clone();
    let mut removed = base.clone();
    removed.remove(8);
    let b = check(&[(name.clone(), join(&removed))], &Options::default())
        .broken
        .unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::Removed, 9), "{b:?}");

    let mut swapped = base.clone();
    swapped.swap(8, 9);
    let b = check(&[(name.clone(), join(&swapped))], &Options::default())
        .broken
        .unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::Reordered, 9), "{b:?}");

    let mut dup = base.clone();
    dup.insert(9, base[8].clone());
    let b = check(&[(name.clone(), join(&dup))], &Options::default())
        .broken
        .unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::Reordered, 10), "{b:?}");

    // A record inserted with a forged seq and prev still breaks the next
    // record's prev.
    let mut ins = base.clone();
    let fake = Record::new(
        9,
        T0,
        chain::hash(&base[8]),
        &record::body::gap("x", None, vec![], ""),
    )
    .to_line();
    ins.insert(9, fake.into_bytes());
    let b = check(&[(name, join(&ins))], &Options::default())
        .broken
        .unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::Reordered, 11), "{b:?}");
}

#[test]
fn truncation_at_the_tail() {
    let (store, _) = build(30, crabitty_plugin_audit_log::log::LogConfig::default());
    let s = segs(&store);
    let base = lines(&s[0].1);
    let last = base.last().unwrap();
    let anchor = (record::parse_line(last).unwrap().seq, chain::hash(last));
    let with_anchor = Options {
        anchor: Some(anchor),
        ..Options::default()
    };
    for cut in [1, 2, 10] {
        let t = base[..base.len() - cut].to_vec();
        let segs = [(s[0].0.clone(), join(&t))];
        // Without an anchor a shorter chain is valid: not detectable from
        // the files alone, but reported as not sealed with an unsigned
        // tail (FORMAT.md 5.1).
        let r = check(&segs, &Options::default());
        assert!(r.ok(), "{r}");
        assert!(!r.sealed);
        // With the anchor kept outside the log it is.
        let r = check(&segs, &with_anchor);
        let b = r.broken.unwrap();
        assert_eq!(b.kind, BreakKind::Truncated, "{b:?}");
    }
    // Torn: cut inside the last line.
    let mut d = s[0].1.clone();
    d.truncate(d.len() - 20);
    let b = check(&[(s[0].0.clone(), d)], &Options::default())
        .broken
        .unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::Torn, base.len()), "{b:?}");
    // The anchor's record replaced: tampered.
    let mut changed = base.clone();
    let n = changed.len();
    changed[n - 1] = changed[n - 2].clone();
    let b = check(&[(s[0].0.clone(), join(&changed))], &with_anchor)
        .broken
        .unwrap();
    assert!(
        matches!(b.kind, BreakKind::Reordered | BreakKind::Tampered),
        "{b:?}"
    );
}

#[test]
fn removed_segments() {
    let (store, _) = build(400, small());
    let s = segs(&store);
    assert!(s.len() >= 5, "{} segments", s.len());
    assert!(check(&s, &Options::default()).ok());
    // A middle segment removed.
    let mut m = s.clone();
    m.remove(2);
    let b = check(&m, &Options::default()).broken.unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::RemovedSegment, 0), "{b:?}");
    assert_eq!(b.segment, s[3].0);
    // Leading segments removed without a retention record.
    let lead = s[2..].to_vec();
    let b = check(&lead, &Options::default()).broken.unwrap();
    assert_eq!(b.kind, BreakKind::RemovedSegment, "{b:?}");
    // The tail of a middle segment cut off (its seal and more).
    let mut cut = s.clone();
    let ls = lines(&cut[1].1);
    cut[1].1 = join(&ls[..ls.len() - 3]);
    let b = check(&cut, &Options::default()).broken.unwrap();
    assert_eq!(
        (b.kind, b.segment.as_str()),
        (BreakKind::Removed, s[2].0.as_str()),
        "{b:?}"
    );
    // The last segment removed: a valid shorter log, caught by the anchor.
    let last = lines(&s.last().unwrap().1);
    let l = last.last().unwrap();
    let anchor = Some((record::parse_line(l).unwrap().seq, chain::hash(l)));
    let short = s[..s.len() - 1].to_vec();
    assert!(check(&short, &Options::default()).ok());
    let b = check(
        &short,
        &Options {
            anchor,
            ..Options::default()
        },
    )
    .broken
    .unwrap();
    assert_eq!(b.kind, BreakKind::Truncated, "{b:?}");
    // An export of the same segments verifies; one missing in the middle
    // does not.
    let export: Vec<u8> = s.iter().flat_map(|(_, d)| d.clone()).collect();
    let r = verify_segments(
        &[("export".into(), export)],
        Mode::Export,
        &Options::default(),
    );
    assert!(r.ok(), "{r}");
    let partial: Vec<u8> = s[1..].iter().flat_map(|(_, d)| d.clone()).collect();
    let r = verify_segments(
        &[("export".into(), partial)],
        Mode::Export,
        &Options::default(),
    );
    assert!(r.ok() && r.starts_after.is_some(), "{r}");
    let holed: Vec<u8> = m.iter().flat_map(|(_, d)| d.clone()).collect();
    let r = verify_segments(
        &[("export".into(), holed)],
        Mode::Export,
        &Options::default(),
    );
    assert_eq!(kind(&r), Some(BreakKind::RemovedSegment), "{r}");
}

fn resign_all(s: &[(String, Vec<u8>)], with: &Signer) -> Vec<(String, Vec<u8>)> {
    // Rebuilds the whole log with another key: a consistent chain, every
    // signature valid, but not the installation's key.
    let mut prev = GENESIS;
    s.iter()
        .map(|(n, d)| {
            let mut out = Vec::new();
            for l in lines(d) {
                let mut r = record::parse_line(&l).unwrap();
                r.prev = prev;
                let line = if record::is_signed(&r.kind) {
                    let k = r.fields.len() - 2;
                    r.fields[k].1 = record::Val::S(with.public_hex());
                    r.fields[k + 1].1 = record::Val::Null;
                    with.sign_line(&r.to_line())
                } else {
                    r.to_line()
                };
                prev = chain::hash(line.as_bytes());
                out.extend_from_slice(line.as_bytes());
                out.push(b'\n');
            }
            (n.clone(), out)
        })
        .collect()
}

#[test]
fn wrong_key() {
    let (store, _) = build(40, small());
    let s = segs(&store);
    let forged = resign_all(&s, &other_signer());
    // Internally consistent: verifies without an expected key...
    let r = check(&forged, &Options::default());
    assert!(r.ok(), "{r}");
    assert_eq!(r.key, Some(other_signer().public_hex()));
    // ...and fails against the installation's exported key.
    let expect = Options {
        expected_key: Some(signer().public()),
        ..Options::default()
    };
    let b = check(&forged, &expect).broken.unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::WrongKey, 1), "{b:?}");
    // A key change in the middle without a key record: segment 0 as
    // written, segment 1 re-signed by another key and chained onto it.
    let mut prev = chain::hash(lines(&s[0].1).last().unwrap());
    let mut out = Vec::new();
    for l in lines(&s[1].1) {
        let mut r = record::parse_line(&l).unwrap();
        r.prev = prev;
        let line = if record::is_signed(&r.kind) {
            let k = r.fields.len() - 2;
            r.fields[k].1 = record::Val::S(other_signer().public_hex());
            r.fields[k + 1].1 = record::Val::Null;
            other_signer().sign_line(&r.to_line())
        } else {
            r.to_line()
        };
        prev = chain::hash(line.as_bytes());
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    let mixed = vec![s[0].clone(), (s[1].0.clone(), out)];
    let b = check(&mixed, &Options::default()).broken.unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::WrongKey, 1), "{b:?}");
    assert_eq!(b.segment, s[1].0);
    // A bad signature byte.
    let mut bad = s.clone();
    let mut ls = lines(&bad[0].1);
    let l0 = ls[0].clone();
    let n = l0.len();
    let mut l0 = l0;
    l0[n - 3] = if l0[n - 3] == b'0' { b'1' } else { b'0' };
    ls[0] = l0;
    bad[0].1 = join(&ls);
    let b = check(&bad, &Options::default()).broken.unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::BadSignature, 1), "{b:?}");
}

#[test]
fn malformed_and_version() {
    let s = one_segment(5);
    let mut ls = lines(&s[0].1);
    ls[2] = b"not json".to_vec();
    let b = check(&[(s[0].0.clone(), join(&ls))], &Options::default())
        .broken
        .unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::Malformed, 3), "{b:?}");
    let mut ls = lines(&s[0].1);
    ls[2] = String::from_utf8(ls[2].clone())
        .unwrap()
        .replace("{\"v\":1", "{\"v\":2")
        .into_bytes();
    let b = check(&[(s[0].0.clone(), join(&ls))], &Options::default())
        .broken
        .unwrap();
    assert_eq!((b.kind, b.line), (BreakKind::Version, 3), "{b:?}");
    let r = check(
        &[(s[0].0.clone(), s[0].1.clone())],
        &Options {
            require_signed: true,
            ..Options::default()
        },
    );
    assert!(r.ok());
}

#[test]
fn unsigned_logs_verify_as_chains_only() {
    let store = crabitty_plugin_audit_log::store::MemStore::new();
    let clock = crabitty_plugin_audit_log::clock::ManualClock::new(T0);
    let mut log = open(&store, &clock, small(), None);
    for i in 0..30 {
        log.append(&record::body::command(&command(i))).unwrap();
    }
    log.close().unwrap();
    let s = segs(&store);
    let r = check(&s, &Options::default());
    assert!(r.ok() && r.signed == 0 && r.unsigned > 0, "{r}");
    assert_eq!(r.key, None);
    let b = check(
        &s,
        &Options {
            require_signed: true,
            ..Options::default()
        },
    )
    .broken
    .unwrap();
    assert_eq!(b.kind, BreakKind::Unsigned);
    // Not detectable without a signature: a consistent rewrite.
    let mut prev = GENESIS;
    let rewritten: Vec<(String, Vec<u8>)> = s
        .iter()
        .map(|(n, d)| {
            let mut out = Vec::new();
            for l in lines(d) {
                let mut r = record::parse_line(&l).unwrap();
                r.prev = prev;
                if r.kind == "command" {
                    r.fields[3].1 = record::Val::S("rewritten".into());
                }
                let line = r.to_line();
                prev = chain::hash(line.as_bytes());
                out.extend_from_slice(line.as_bytes());
                out.push(b'\n');
            }
            (n.clone(), out)
        })
        .collect();
    assert!(check(&rewritten, &Options::default()).ok());
}

#[test]
fn key_change_with_a_key_record_is_accepted() {
    let store = crabitty_plugin_audit_log::store::MemStore::new();
    let clock = crabitty_plugin_audit_log::clock::ManualClock::new(T0);
    let mut log = open(&store, &clock, small(), Some(signer()));
    log.append(&record::body::command(&command(1))).unwrap();
    log.close().unwrap();
    drop(log);
    // The keychain lost the key: a new one.
    let mut log = open(&store, &clock, small(), Some(other_signer()));
    log.append(&record::body::command(&command(2))).unwrap();
    log.close().unwrap();
    let s = segs(&store);
    let r = check(&s, &Options::default());
    assert!(r.ok(), "{r}");
    assert!(s[0].1.windows(12).any(|w| w == b"\"kind\":\"key\""));
    // With the old key expected, the change is a wrong key.
    let b = check(
        &s,
        &Options {
            expected_key: Some(signer().public()),
            ..Options::default()
        },
    )
    .broken
    .unwrap();
    assert_eq!(b.kind, BreakKind::WrongKey);
}
