//! The bodies of the cargo-fuzz targets (`fuzz/`): `records` and `proto`,
//! shared with the stable tests (`tests/record_mutation.rs`,
//! `tests/audit_channel.rs`), which also replay the fuzz project's seeds and
//! regressions; `frames` and `stream_redact`, replayed by
//! `tests/output_fuzz.rs`; `directory` (the SSH Manager's published host
//! list and the scope resolved over it), replayed by `tests/directory.rs`.
//!
//! The first byte selects what the rest is fed to:
//! 0: lines to the strict parser (a parsed record must re-encode to its
//! line exactly); 1: the verifier in export mode; 2: the verifier in
//! directory mode, split into segments at `\x00`; 3: the event decoder; 4:
//! the UI-event decoder; 5: the redactor; 6: the verifier in directory
//! mode over fork shapes (segments split at `\x00`, and the first
//! segment's second half written again after it, as a second writer
//! would), with the fork report's invariants.

use crabitty_plugin_rpc::value::Value;

use crate::record;
use crate::verify::{self, Mode, Options};

/// Runs one input; panics only on a broken invariant.
pub fn records(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    match sel % 7 {
        0 => {
            for l in rest.split(|&b| b == b'\n') {
                if let Ok(r) = record::parse_line(l)
                    && r.known()
                {
                    assert_eq!(r.to_line().as_bytes(), l, "parsed record is not canonical");
                }
            }
        }
        1 => {
            let r = verify::verify_segments(
                &[("export".into(), rest.to_vec())],
                Mode::Export,
                &Options::default(),
            );
            assert!(r.records <= rest.len() as u64);
        }
        2 => {
            let segs: Vec<(String, Vec<u8>)> = rest
                .split(|&b| b == 0)
                .enumerate()
                .map(|(i, d)| (format!("seg-{i:010}-20261116.jsonl"), d.to_vec()))
                .collect();
            let anchor = Some((3, [0u8; 32]));
            let _ = verify::verify_segments(
                &segs,
                Mode::Directory,
                &Options {
                    anchor,
                    ..Options::default()
                },
            );
        }
        3 => {
            let _ = Vec::<crate::wit::Event>::from_bytes(rest);
        }
        4 => {
            let _ = crate::wit::UiEvent::from_bytes(rest);
        }
        6 => forks(rest),
        _ => {
            let text = String::from_utf8_lossy(rest);
            let out = crate::redact::redact(&text);
            assert!(out.len() <= text.len() + 64 * (text.len() + 1));
        }
    }
}

fn forks(rest: &[u8]) {
    let mut segs: Vec<(String, Vec<u8>)> = rest
        .split(|&b| b == 0)
        .enumerate()
        .map(|(i, d)| (format!("seg-{i:010}-20261116.jsonl"), d.to_vec()))
        .collect();
    if let Some((_, first)) = segs.first_mut() {
        let lines: Vec<Vec<u8>> = first
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        if lines.len() > 2 {
            let mut out = Vec::new();
            for l in lines.iter().chain(&lines[lines.len() / 2..]) {
                out.extend_from_slice(l);
                out.push(b'\n');
            }
            *first = out;
        }
    }
    let total: usize = segs.iter().map(|(_, d)| d.len()).sum();
    let r = verify::verify_segments(&segs, Mode::Directory, &Options::default());
    assert!(r.records <= total as u64);
    for f in &r.forks {
        for b in [&f.existing, &f.new] {
            assert_eq!(b.first_seq, f.seq);
            assert!(b.last_seq >= b.first_seq);
            assert!(b.first.line >= 1 && b.last.line >= 1);
        }
    }
    if !r.forks.is_empty() {
        assert!(r.broken.is_some(), "a fork is a break");
    }
    assert!(r.state_words().len() <= 512);
}

/// The body of the cargo-fuzz target `frames`: any bytes as an output
/// file, as a frame, as an event sequence and as a spool file. Never a
/// panic; memory bounded by the reader's limits.
pub fn frames(data: &[u8]) {
    use crate::frames::{self, FrameRef};
    use crate::okey::OutputKey;
    use crate::outstore::OutStore;
    use crate::store::{MemStore, Store};

    let key = OutputKey::from_bytes([0x42; 32]);
    if let Ok(ev) = frames::decode_events(data) {
        assert!(ev.len() <= data.len() / 5 + 1);
    }
    let _ = frames::decompress_events(data);
    let _ = frames::parse_file_header(data);
    // As a file: every frame it holds, read as a record would name it.
    let files = MemStore::new();
    let name = "out-0000000000-20261116.bin";
    files.put(name, data.to_vec());
    let mut at = frames::FILE_HEADER;
    for _ in 0..64 {
        let Some(rest) = data.get(at..) else { break };
        let Ok((raw, n)) = frames::parse_frame(rest) else {
            break;
        };
        let hash = frames::hex(&frames::out_hash(&raw.id, &[0; frames::BLIND], &[]));
        let f = FrameRef {
            file: name.into(),
            offset: at as u64,
            stored: n as u64,
            frame: frames::hex(&raw.id),
            hash,
        };
        for k in [None, Some(&key)] {
            let _ = frames::read_frame(&files, &f, k);
            let _ = frames::read_frame_limited(&files, &f, k, 4096);
        }
        at += n;
    }
    // As a spool file.
    let spool = MemStore::new();
    spool.put("x.part", data.to_vec());
    if let Ok(st) = OutStore::open(
        Box::new(MemStore::new()),
        Box::new(spool),
        "0123456789abcdef",
    ) {
        for k in [None, Some(&key)] {
            if let Ok(s) = st.spool_read("x.part", k) {
                assert!(s.events.len() <= data.len());
            }
        }
    }
    let _ = files.len(name);
}

/// The body of the cargo-fuzz target `stream_redact`: the first byte
/// gives how many split points follow (one byte each, positions scaled to
/// the rest); the rest is output. Any split gives the same redacted
/// output as none, and the output stays within its bound.
pub fn stream_redact(data: &[u8]) {
    use crate::redact::Redactor;
    use crate::redact_stream::{MAX_MARK, StreamRedactor, redact_all};

    static R: std::sync::OnceLock<Redactor> = std::sync::OnceLock::new();
    let r = R.get_or_init(Redactor::builtin);
    let Some((&n, rest)) = data.split_first() else {
        return;
    };
    let n = usize::from(n % 8).min(rest.len());
    let (points, input) = rest.split_at(n);
    let (whole, fired) = redact_all(r, input);
    assert!(whole.len() <= MAX_MARK * input.len() + MAX_MARK);
    let mut cuts: Vec<usize> = points
        .iter()
        .map(|&p| usize::from(p) * input.len() / 255)
        .collect();
    cuts.sort_unstable();
    let mut s = StreamRedactor::new();
    let mut out = Vec::new();
    let mut at = 0;
    for c in cuts.into_iter().chain(std::iter::once(input.len())) {
        s.push(r, &input[at..c], &mut out);
        at = c;
    }
    s.finish(r, &mut out);
    assert_eq!(out, whole, "a split changed the output");
    assert_eq!(s.fired(), fired.as_slice());
    // Recording mode: the same for any split, and every time point lies
    // within what was written.
    let rec_whole = crate::redact_stream::redact_all_recording(r, input);
    let mut s = StreamRedactor::for_recording();
    let mut out = Vec::new();
    let mut at = 0;
    for (i, c) in cuts2(points, input.len()).into_iter().enumerate() {
        s.push_at(r, i as u64, &input[at..c], &mut out);
        at = c;
    }
    s.finish(r, &mut out);
    assert_eq!(out, rec_whole, "a split changed the recording");
    assert!(s.take_points().iter().all(|(p, _)| *p <= out.len()));
}

/// The split points of [`stream_redact`], with the end.
fn cuts2(points: &[u8], len: usize) -> Vec<usize> {
    let mut cuts: Vec<usize> = points.iter().map(|&p| usize::from(p) * len / 255).collect();
    cuts.sort_unstable();
    cuts.push(len);
    cuts
}

/// The `proto` target: the bytes as one request message on an admin's
/// channel of a server over a small fixture log, answered on this thread;
/// then the same bytes as an answer to the reading side's decoder. Every
/// answer the server sends is at most 48 KiB and passes the reading side's
/// bounds; nothing panics.
pub fn proto(data: &[u8]) {
    use crate::proto::{self, ServeInfo, Server, ServerIo};
    use crate::reader::{Answer, Ask, Ticket};
    use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelOpened, ChannelPeer, ClientRole};

    struct Io {
        engine: crate::query::Engine,
        sent: Vec<Vec<u8>>,
        answers: Vec<(Ticket, Answer)>,
    }
    impl ServerIo for Io {
        fn send(&mut self, _: u64, bytes: &[u8]) -> Result<(), bool> {
            self.sent.push(bytes.to_vec());
            Ok(())
        }
        fn close(&mut self, _: u64) {}
        fn ask(&mut self, t: Ticket, a: Ask) {
            let ans = crate::reader::run(&mut self.engine, a);
            self.answers.push((t, ans));
        }
        fn cancel(&mut self, _: Ticket) -> bool {
            false
        }
        fn access(&mut self, _: &crate::record::Body) {}
        fn info(&mut self) -> ServeInfo {
            ServeInfo {
                version: "0".into(),
                machine: Some("fuzz".into()),
                ..ServeInfo::default()
            }
        }
    }

    let _ = proto::decode_reply(data);
    let mut io = Io {
        engine: crate::query::Engine::new(fixture(), std::sync::Arc::new(crate::query::NoOutput)),
        sent: Vec::new(),
        answers: Vec::new(),
    };
    let mut s = Server::new();
    s.on_peer(ChannelPeer {
        chan: 1,
        admin: true,
    });
    s.on_event(
        &mut io,
        ChannelEvent::Opened(ChannelOpened {
            chan: 1,
            client: 1,
            role: ClientRole::ReadWrite,
            name: proto::CHANNEL.into(),
        }),
    );
    s.on_event(&mut io, ChannelEvent::Data(1, data.to_vec()));
    for _ in 0..4 {
        for (t, a) in std::mem::take(&mut io.answers) {
            s.on_answer(t, a);
        }
        s.flush(&mut io);
    }
    for m in &io.sent {
        assert!(m.len() <= proto::MAX_ANSWER, "an answer over 48 KiB");
        assert!(
            proto::decode_reply(m).is_ok(),
            "an answer the reading side refuses"
        );
    }
}

/// The published host list read from `data`, and a scope resolved over
/// it with every kind of word: every bound holds.
pub fn directory(data: &[u8]) {
    use std::collections::{BTreeMap, BTreeSet};

    use crate::directory::{self as d, Directory};
    use crate::scope::{self, Choice, Switches};

    let dir = Directory::parse(data);
    assert!(dir.hosts.len() < d::MAX_LINES, "more hosts than lines");
    assert!(dir.marked().count() <= d::MAX_MARKED, "too many marked");
    let clean = |s: &str| !s.chars().any(char::is_control);
    for (i, h) in dir.hosts.iter().enumerate() {
        assert!(d::alias_ok(&h.alias), "an alias the rule refuses");
        assert!(
            !dir.hosts[..i]
                .iter()
                .any(|o| o.alias.eq_ignore_ascii_case(&h.alias)),
            "an alias twice"
        );
        assert!(h.tags.len() <= d::MAX_TAGS && h.names.len() <= d::MAX_NAMES);
        assert!(h.tags.iter().all(|t| t.len() <= d::MAX_TAG && clean(t)));
        assert!(
            h.names
                .iter()
                .all(|n| n.len() <= d::MAX_NAME && clean(n) && !n.contains('%'))
        );
        assert!(
            h.group
                .as_deref()
                .is_none_or(|g| g.len() <= d::MAX_GROUP && clean(g))
        );
        assert!(
            h.env
                .as_deref()
                .is_none_or(|e| e.len() <= d::MAX_ENV && clean(e))
        );
    }
    // Words named after what the list holds, and the input's own text.
    let text = String::from_utf8_lossy(&data[..data.len().min(512)]).into_owned();
    let mut parts: Vec<(String, Option<usize>)> = text
        .split_whitespace()
        .take(32)
        .map(|w| (w.to_owned(), None))
        .collect();
    if let Some(h) = dir.hosts.first() {
        if let Some(g) = &h.group {
            parts.push((format!("on:group:{g}"), None));
        }
        if let Some(t) = h.tags.first() {
            parts.push((format!("on:tag:{t}"), None));
        }
        parts.push((format!("skip:{}", h.alias), None));
    }
    parts.push(("on:remote".into(), None));
    let (words, _) = scope::take_words(parts);
    for sw in [
        Switches::default(),
        Switches {
            local: false,
            remote: true,
        },
    ] {
        let s = scope::resolve(
            &words,
            sw,
            &Choice::Nothing,
            &dir,
            &BTreeMap::new(),
            &BTreeSet::new(),
        );
        assert!(s.remote.len() <= crate::remote::MAX_SCOPE_HOSTS);
        assert!(s.hosts_filter.len() <= crate::query::MAX_HOSTS);
        assert!(s.remote.iter().all(|a| crate::remote::alias_ok(a)));
    }
}

/// A small data folder with a signed chain, made once per process.
fn fixture() -> std::path::PathBuf {
    use std::sync::OnceLock;
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "audit-proto-fuzz-{}-{}",
            std::process::id(),
            crate::runinfo::random_id()
        ));
        let store = crate::store::DirStore::new(dir.join(crate::folder::V2_CHAIN))
            .expect("a temporary folder");
        let clock = crate::clock::ManualClock::new(20_773 * crate::clock::DAY_MS);
        let (mut log, _) = crate::log::AuditLog::open(
            Box::new(store),
            Box::new(clock.clone()),
            crate::log::LogConfig {
                version: record::V2,
                ..crate::log::LogConfig::default()
            },
            Some(crate::chain::Signer::from_seed(&[5; 32])),
        )
        .expect("a fixture log");
        for i in 1..=12u64 {
            clock.advance(10);
            let b = record::body2::Begin {
                run: "00000000000000aa".into(),
                pane: i % 3,
                cmd: i,
                command: Some(format!("make step-{i}")),
                cwd: Some("/srv".into()),
                started: 20_773 * crate::clock::DAY_MS + i * 10,
                ..Default::default()
            };
            let e = record::body2::End {
                state: "finished".into(),
                exit: Some((i % 2) as i64),
                finished: 20_773 * crate::clock::DAY_MS + i * 10 + 3,
                ..Default::default()
            };
            let _ = log.append(&record::body2::command(
                &b,
                &e,
                &record::body2::OutRef::off(),
            ));
        }
        let _ = log.close();
        dir
    })
    .clone()
}
