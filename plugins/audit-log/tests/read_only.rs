//! A reader in another process than the one that writes the log (a
//! command, an agent's tool, the text client): it never takes the data
//! folder's lock, never creates `index/`, never changes an index file, and
//! still answers from the chain.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{T0, signer, temp_dir};

use crabitty_plugin_audit_log::clock::{Clock, ManualClock};
use crabitty_plugin_audit_log::folder::{self, Instance};
use crabitty_plugin_audit_log::index;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::query::{Engine, Filter, NoOutput};
use crabitty_plugin_audit_log::reader::{Answer, Ask, Reader};
use crabitty_plugin_audit_log::record::{self, body2};
use crabitty_plugin_audit_log::store::DirStore;

const RUN: &str = "00000000000000aa";

/// A version 2 chain writer in `data/log2` (as the owner writes it; the
/// tests here do not take the lock unless they say so).
struct W {
    log: AuditLog,
    clock: ManualClock,
}

impl W {
    fn new(data: &Path) -> Self {
        let clock = ManualClock::new(T0);
        let (mut log, _) = AuditLog::open(
            Box::new(DirStore::new(data.join("log2")).unwrap()),
            Box::new(clock.clone()),
            LogConfig {
                version: record::V2,
                ..LogConfig::default()
            },
            Some(signer()),
        )
        .unwrap();
        let who = body2::Identity {
            run: RUN.into(),
            host_kind: "gui".into(),
            instance: "primary".into(),
            ..Default::default()
        };
        log.append(&body2::session("start", "1", "0", true, &who))
            .unwrap();
        Self { log, clock }
    }

    fn cmd(&mut self, i: u64) {
        self.clock.advance(10);
        let b = body2::Begin {
            run: RUN.into(),
            pane: 1 + i % 3,
            tab: 1,
            window: 1,
            cmd: i + 1,
            command: Some(format!("job {i}")),
            cwd: Some("/srv".into()),
            host: Some("box".into()),
            started: self.clock.now_ms(),
            ..Default::default()
        };
        self.log.append(&body2::begin(&b)).unwrap();
        if i.is_multiple_of(2) {
            let v = body2::Via::new(
                "web1",
                None,
                None,
                None,
                Some("acme"),
                body2::MARKS_INJECTED,
                crabitty_plugin_audit_log::describe::SSH_MANAGER,
            )
            .unwrap();
            self.log
                .append(&body2::remote(&body2::Remote::after_begin(&b, &v, None)))
                .unwrap();
        }
        self.clock.advance(3);
        let e = body2::End {
            state: "finished".into(),
            exit: Some(0),
            finished: self.clock.now_ms(),
            duration_ms: Some(3),
            ..Default::default()
        };
        self.log
            .append(&body2::command(&b, &e, &body2::OutRef::off()))
            .unwrap();
        self.log.end_batch().unwrap();
    }
}

fn owner(data: &Path) -> Engine {
    Engine::new(data, Arc::new(NoOutput))
}

fn reader(data: &Path) -> Engine {
    Engine::read_only(data, Arc::new(NoOutput))
}

fn commands(e: &mut Engine, f: &Filter) -> Vec<String> {
    let mut v: Vec<String> = e
        .search(f, None, 500)
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r.command)
        .collect();
    v.sort();
    v
}

fn expected(n: u64) -> Vec<String> {
    let mut v: Vec<String> = (0..n).map(|i| format!("job {i}")).collect();
    v.sort();
    v
}

/// The bytes of every file under `index/` (empty when there is none).
fn index_files(data: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let Ok(rd) = std::fs::read_dir(data.join(index::INDEX_DIR)) else {
        return Vec::new();
    };
    let mut v: Vec<(PathBuf, Vec<u8>)> = rd
        .map(|e| {
            let p = e.unwrap().path();
            let b = std::fs::read(&p).unwrap();
            (PathBuf::from(p.file_name().unwrap()), b)
        })
        .collect();
    v.sort();
    v
}

#[test]
fn a_reader_creates_no_index_folder() {
    // Broken: the reader makes `index/` (two writers of the index would
    // then exist). This is the test that fails if `open_read_only` were
    // replaced by `open`: `open` creates the folder and its files.
    let data = temp_dir("ro-noindex");
    let mut w = W::new(&data);
    for i in 0..20 {
        w.cmd(i);
    }
    let mut r = reader(&data);
    assert_eq!(commands(&mut r, &Filter::default()), expected(20));
    // The connection's facts are indexed in memory too.
    let f = Filter {
        via: Some("web1".into()),
        ..Filter::default()
    };
    assert_eq!(commands(&mut r, &f).len(), 10);
    // Details, the timeline, panes and the record list only read.
    let id = r.search(&Filter::text("job 4"), None, 5).unwrap().rows[0]
        .id
        .clone();
    assert!(r.details(&id).unwrap().remote.is_some());
    assert!(!r.panes(None, None).unwrap().is_empty());
    assert!(
        !r.timeline(RUN, 2, &crabitty_plugin_audit_log::query::At::Newest, 5, 0)
            .unwrap()
            .rows
            .is_empty()
    );
    // More records: the reader sees them, still without a folder.
    w.cmd(20);
    assert_eq!(commands(&mut r, &Filter::default()), expected(21));
    assert!(!data.join(index::INDEX_DIR).exists());
    assert!(r.index("log2").unwrap().read_only());
    // The reader thread of such a reader likewise.
    let th = Reader::spawn_read_only(data.clone(), Arc::new(NoOutput)).unwrap();
    th.ask(
        1,
        Ask::Search {
            filter: Filter::default(),
            cursor: None,
            limit: 500,
            bytes: usize::MAX,
        },
    );
    match th.wait(1, Duration::from_secs(20)) {
        Some(Answer::Hits(h)) => assert_eq!(h.rows.len(), 21),
        other => panic!("{other:?}"),
    }
    th.nudge();
    drop(th);
    assert!(!data.join(index::INDEX_DIR).exists());
    let _ = std::fs::remove_dir_all(&data);
}

/// The segment files of `data/log2` and their lengths.
fn segment_lengths(data: &Path) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = std::fs::read_dir(data.join("log2"))
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap().len(),
            )
        })
        .collect();
    v.sort();
    v
}

#[test]
fn a_reader_beside_a_writing_owner_leaves_the_index_files_as_they_would_be() {
    // Broken: the reader writes, cuts or extends an index file while the
    // owner keeps it (the files would differ from a run of the same chain
    // without the reader), or misses rows the chain holds.
    let n = 150;
    let a = temp_dir("ro-beside-a");
    let mut w = W::new(&a);
    let stop = Arc::new(AtomicBool::new(false));
    let searches = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let handle = {
        let d = a.clone();
        let stop = Arc::clone(&stop);
        let searches = Arc::clone(&searches);
        std::thread::spawn(move || {
            let mut r = reader(&d);
            while !stop.load(Ordering::SeqCst) {
                let _ = r.search(&Filter::default(), None, 500);
                searches.fetch_add(1, Ordering::SeqCst);
                std::thread::yield_now();
            }
            commands(&mut r, &Filter::default())
        })
    };
    // The reader runs before the owner writes on.
    while searches.load(Ordering::SeqCst) < 1 {
        std::thread::yield_now();
    }
    // The owner writes the chain and keeps its index after each command;
    // the chain's state at each of those moments is noted.
    let mut o = owner(&a);
    let mut states = Vec::new();
    for i in 0..n {
        w.cmd(i);
        o.refresh().unwrap();
        states.push(segment_lengths(&a));
    }
    stop.store(true, Ordering::SeqCst);
    let seen = handle.join().unwrap();
    assert_eq!(seen, expected(n), "the reader sees every row");
    // The same chain, state by state, in a folder no reader reads: the
    // owner there catches up at the same moments.
    let b = temp_dir("ro-beside-b");
    std::fs::create_dir_all(b.join("log2")).unwrap();
    let mut ob = owner(&b);
    for st in &states {
        for (name, len) in st {
            let all = std::fs::read(a.join("log2").join(name)).unwrap();
            std::fs::write(b.join("log2").join(name), &all[..*len as usize]).unwrap();
        }
        ob.refresh().unwrap();
    }
    let fa = index_files(&a);
    let fb = index_files(&b);
    assert_eq!(fa.len(), 2);
    assert_eq!(
        fa, fb,
        "the index files are those of a run without the reader"
    );
    // A reader that loads the owner's matching files answers the same.
    let mut r = reader(&a);
    assert_eq!(commands(&mut r, &Filter::default()), expected(n));
    assert_eq!(r.index("log2").unwrap().rebuilds, 0, "the files were used");
    assert_eq!(index_files(&a), fb);
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn a_header_ahead_of_or_behind_its_rows_is_tolerated_and_left_alone() {
    // Broken: the reader cuts bytes past the header's counts (the owner's
    // next rows), or fails when the header counts rows the file does not
    // have yet.
    let data = temp_dir("ro-header");
    let mut w = W::new(&data);
    for i in 0..30 {
        w.cmd(i);
    }
    owner(&data).refresh().unwrap();
    let rows = data.join(index::INDEX_DIR).join("log2.rows");
    let text = data.join(index::INDEX_DIR).join("log2.text");
    // Behind: rows and text past the header's counts (an owner mid-write).
    let mut rb = std::fs::read(&rows).unwrap();
    rb.extend_from_slice(&[0xab; index::ROW * 2]);
    std::fs::write(&rows, &rb).unwrap();
    let mut tb = std::fs::read(&text).unwrap();
    tb.extend_from_slice(b"junk");
    std::fs::write(&text, &tb).unwrap();
    let before = index_files(&data);
    let mut r = reader(&data);
    assert_eq!(commands(&mut r, &Filter::default()), expected(30));
    assert_eq!(r.index("log2").unwrap().rebuilds, 0, "the files were used");
    assert_eq!(index_files(&data), before, "nothing was cut");
    // Ahead: the header counts more rows than the file holds.
    let cut = rb.len() - index::ROW * 5;
    std::fs::write(&rows, &rb[..cut]).unwrap();
    let before = index_files(&data);
    let mut r = reader(&data);
    assert_eq!(commands(&mut r, &Filter::default()), expected(30));
    assert!(r.index("log2").unwrap().rebuilds >= 1, "built in memory");
    assert_eq!(index_files(&data), before, "nothing was written");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn an_index_of_another_layout_is_not_touched_and_the_rows_still_come() {
    // Broken: the reader rebuilds the files of an older layout (only the
    // owner may), or answers nothing until the owner has.
    let data = temp_dir("ro-layout");
    let mut w = W::new(&data);
    for i in 0..12 {
        w.cmd(i);
    }
    owner(&data).refresh().unwrap();
    let rows = data.join(index::INDEX_DIR).join("log2.rows");
    let mut b = std::fs::read(&rows).unwrap();
    b[8..12].copy_from_slice(&1u32.to_le_bytes());
    std::fs::write(&rows, &b).unwrap();
    let before = index_files(&data);
    let mut r = reader(&data);
    assert_eq!(commands(&mut r, &Filter::default()), expected(12));
    let f = Filter {
        group: Some("acme".into()),
        ..Filter::default()
    };
    assert_eq!(commands(&mut r, &f).len(), 6);
    assert_eq!(index_files(&data), before);
    // The owner, later, builds it again.
    let mut o = owner(&data);
    assert_eq!(commands(&mut o, &Filter::default()), expected(12));
    assert_ne!(index_files(&data), before);
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn after_a_read_only_open_the_folder_still_opens_as_its_primary() {
    // Broken: the reader took the data folder's lock, so the next window
    // or daemon would become a secondary instance and fork its own chain.
    let data = temp_dir("ro-lock");
    let mut w = W::new(&data);
    for i in 0..5 {
        w.cmd(i);
    }
    let mut r = reader(&data);
    assert_eq!(commands(&mut r, &Filter::default()), expected(5));
    let th = Reader::spawn_read_only(data.clone(), Arc::new(NoOutput)).unwrap();
    th.ask(
        1,
        Ask::Search {
            filter: Filter::default(),
            cursor: None,
            limit: 10,
            bytes: usize::MAX,
        },
    );
    assert!(matches!(
        th.wait(1, Duration::from_secs(20)),
        Some(Answer::Hits(_))
    ));
    // The reader and its thread are still open here.
    let opened = folder::open(&data, "00000000000000bb", T0).unwrap();
    assert_eq!(opened.instance, Instance::Primary);
    assert_eq!(opened.chain, folder::V2_CHAIN);
    drop(opened);
    drop(th);
    drop(r);
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn a_reader_of_a_large_log_builds_from_its_newest_part_and_says_so() {
    // Broken: a reader without usable files reads a log of any size into
    // memory, or hides that older entries were not searched.
    let data = temp_dir("ro-large");
    let mut w = W::new(&data);
    w.cmd(0);
    // A big old segment: padding records that make no rows.
    w.clock.advance(crabitty_plugin_audit_log::clock::DAY_MS);
    let pad = "p".repeat(60 << 10);
    let need = index::MAX_MEMORY_CHAIN / (60 << 10) + 8;
    for _ in 0..need {
        w.log
            .append(
                &record::body::gap("padding", None, vec![], &pad)
                    .at(record::V2)
                    .unwrap(),
            )
            .unwrap();
    }
    w.log.end_batch().unwrap();
    w.clock.advance(crabitty_plugin_audit_log::clock::DAY_MS);
    w.cmd(1);
    let segs = std::fs::read_dir(data.join("log2")).unwrap().count();
    assert!(segs >= 3, "{segs} segments");
    let mut r = reader(&data);
    let h = r.search(&Filter::default(), None, 500).unwrap();
    let got: Vec<String> = h.rows.iter().filter_map(|x| x.command.clone()).collect();
    assert!(got.contains(&"job 1".to_owned()), "{got:?}");
    assert!(!got.contains(&"job 0".to_owned()), "{got:?}");
    assert!(r.index("log2").unwrap().cut());
    assert_eq!(
        h.note.as_deref(),
        Some(crabitty_plugin_audit_log::query::NOTE_NOT_SEARCHED)
    );
    assert!(!data.join(index::INDEX_DIR).exists());
    let _ = std::fs::remove_dir_all(&data);
}
