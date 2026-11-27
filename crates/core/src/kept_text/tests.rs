//! Tests of the kept text. Every file they touch is in a folder of their
//! own under the system's temporary folder, handed to the store as its
//! state folder: nothing here reads the user's folders.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
use crabitty_vt_core::snapshot::SaveOptions;
use crabitty_vt_core::{Config, Size, Terminal};

use super::files::{self, FILE_MAX};
use super::*;
use crate::window_registry::{self, PaneRecord};

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kept-text-test-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn id(n: u8) -> InstanceId {
    InstanceId([n; 16])
}

fn term(text: &str) -> Arc<Mutex<Terminal>> {
    let mut t = Terminal::new(Config {
        size: Size::new(40, 6),
        ..Config::default()
    });
    t.advance(text.as_bytes());
    Arc::new(Mutex::new(t))
}

fn pane(store: &KeptText, n: u64, t: &Arc<Mutex<Terminal>>) -> KeptPane {
    KeptPane {
        pane: n,
        terminal: Arc::downgrade(t),
        mark: store.new_mark(),
    }
}

fn text_dir(state: &Path) -> PathBuf {
    state.join(FOLDER)
}

fn file(state: &Path, instance: InstanceId, pane: u64) -> PathBuf {
    text_dir(state).join(files::name(instance, pane))
}

/// Waits until `cond` holds (the store's thread works in real time).
fn eventually(what: &str, cond: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until the store's thread has nothing left to do now.
fn settled(store: &KeptText) {
    eventually("the store settles", || {
        store.with_state(|s| {
            s.jobs.is_empty()
                && !s.saving
                && !s.working
                && KeptText::due(s, Instant::now()).is_none()
        })
    });
}

/// Writes `bytes` as a private file (mode 0600).
fn plant(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn encoded(instance: InstanceId, pane: u64, text: &str, saved_ms: u64) -> Vec<u8> {
    let t = term(text);
    let t = t.lock().unwrap();
    crabitty_session_proto::scrollback_file::encode_scrollback(
        wire::SessionId(files::session_of(instance)),
        wire::PaneId(pane),
        saved_ms,
        &t.save_state(&SaveOptions { history_rows: None }),
        &t.engine_params(),
    )
    .unwrap()
}

/// A plain window record of one tab with the given panes side by side.
fn plain(panes: &[u64]) -> WindowRecord {
    let leaf = |p: u64| Node::Leaf(wire::PaneId(p));
    let root = panes[1..]
        .iter()
        .fold(leaf(panes[0]), |acc, p| Node::Split {
            axis: crabitty_session_proto::intent::Axis::Horizontal,
            ratio_bits: 0.5f32.to_bits(),
            first: Box::new(acc),
            second: Box::new(leaf(*p)),
        });
    let facts = |p: u64| PaneFacts {
        pane: wire::PaneId(p),
        instance: wire::Instance(1),
        profile: None,
        program: String::new(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    };
    let layout = LayoutDoc {
        rev: 0,
        daemon_now_ms: 0,
        session: wire::SessionId(0),
        name: "w".into(),
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        tabs: vec![TabDoc {
            id: wire::TabId(1),
            name: None,
            root,
            focused: wire::PaneId(panes[0]),
            zoomed: None,
            history: Vec::new(),
            bell: false,
            activity: false,
            progress: Progress::None,
        }],
        active_tab: wire::TabId(1),
        tray: Vec::new(),
        panes: panes.iter().map(|p| facts(*p)).collect(),
    };
    WindowRecord::new(
        WindowKind::Plain {
            name: "w".into(),
            layout,
            panes: panes
                .iter()
                .map(|p| PaneRecord {
                    pane: *p,
                    profile: None,
                    folder: None,
                    custom_program: false,
                })
                .collect(),
        },
        80,
        24,
    )
}

fn document(instance: InstanceId, windows: Vec<WindowRecord>) -> Document {
    Document {
        instance,
        written_ms: window_registry::now_ms(),
        adopted: Vec::new(),
        attempts: 0,
        windows,
        quit: false,
    }
}

/// Writes a record file as the registry does.
fn write_record(state: &Path, doc: &Document) {
    let dir = state.join(window_registry::store::FOLDER);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    plant(
        &dir.join(format!("{}.reg", doc.instance.to_hex())),
        &window_registry::encode(doc).unwrap(),
    );
}

fn on_store(state: &Path) -> KeptText {
    let store = KeptText::new();
    store.set_on(true, state);
    settled(&store);
    store
}

// ------------------------------------------------------------- names

#[test]
fn names_are_made_only_of_the_id_and_the_pane() {
    let n = files::name(id(0xab), 42);
    assert_eq!(n, format!("{}-42.snap", "ab".repeat(16)));
    assert_eq!(files::parse_name(&n), Some((id(0xab), 42)));
    assert_eq!(
        files::parse_name(&files::name(id(1), u64::MAX)),
        Some((id(1), u64::MAX))
    );
    let hex = "ab".repeat(16);
    for bad in [
        format!("{hex}-042.snap"),
        format!("{hex}-.snap"),
        format!("{hex}--1.snap"),
        format!("{hex}-1-2.snap"),
        format!("{hex}-1.snap.tmp"),
        format!("{}-1.snap", "AB".repeat(16)),
        format!("{}-1.snap", "ab".repeat(15)),
        format!("../{hex}-1.snap"),
        format!("{hex}-1/../x.snap"),
        format!("{hex}-99999999999999999999.snap"),
        "x-1.snap".to_owned(),
    ] {
        assert_eq!(files::parse_name(&bad), None, "{bad}");
    }
}

// ------------------------------------------------------------- saving

#[test]
fn a_changed_pane_is_saved_privately_and_only_while_on() {
    let state = scratch("save");
    let off = KeptText::new();
    let t = term("hello kept\r\n");
    off.window_panes(WindowId(1), id(1), vec![pane(&off, 7, &t)]);
    assert!(!off.is_on());
    assert!(!text_dir(&state).exists(), "off writes nothing");
    assert!(!off.with_state(|s| s.thread), "off starts no thread");

    let store = on_store(&state);
    store.window_panes(WindowId(1), id(1), vec![pane(&store, 7, &t)]);
    let path = file(&state, id(1), 7);
    eventually("the file", || path.exists());
    settled(&store);
    let dir = fs::symlink_metadata(text_dir(&state)).unwrap();
    assert_eq!(dir.mode() & 0o777, 0o700);
    let m = fs::symlink_metadata(&path).unwrap();
    assert_eq!(m.mode() & 0o777, 0o600);
    assert!(m.is_file());
    // No temporary file is left.
    let names: Vec<_> = fs::read_dir(text_dir(&state))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    // What was written reads back as the pane's text.
    let (back, _) = files::decode(&fs::read(&path).unwrap(), id(1), 7).unwrap();
    let t2 = Terminal::restore_state(&back, Config::default()).unwrap();
    let rows = String::from_utf8(crate::restore::styled_rows(&t2, 100)).unwrap();
    assert!(rows.contains("hello kept"), "{rows:?}");
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn an_unchanged_pane_is_not_saved_again() {
    let state = scratch("unchanged");
    let store = on_store(&state);
    let t = term("one\r\n");
    let p = pane(&store, 3, &t);
    let mark = Arc::clone(&p.mark);
    store.window_panes(WindowId(1), id(1), vec![p]);
    let path = file(&state, id(1), 3);
    eventually("the file", || path.exists());
    settled(&store);
    assert!(!mark.is_set(), "the save cleared the flag");
    let first = fs::symlink_metadata(&path).unwrap().ino();
    // A report of the same pane, unchanged, writes nothing.
    let again = KeptPane {
        pane: 3,
        terminal: Arc::downgrade(&t),
        mark: Arc::clone(&mark),
    };
    store.window_panes(WindowId(1), id(1), vec![again]);
    settled(&store);
    assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), first);
    // A change waits for the interval: due only after 60 s.
    mark.mark();
    store.with_state(|s| {
        assert!(KeptText::due(s, Instant::now()).is_none());
        assert!(KeptText::due(s, Instant::now() + SAVE_INTERVAL).is_some());
    });
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn a_snapshot_holds_at_most_the_rows_a_restore_shows() {
    let state = scratch("rows");
    let mut t = Terminal::new(Config {
        size: Size::new(20, 4),
        limits: crabitty_vt_core::Limits {
            scrollback_rows: 20_000,
            ..crabitty_vt_core::Limits::default()
        },
        ..Config::default()
    });
    let mut text = String::new();
    for i in 0..10_100 {
        text.push_str(&format!("{i}\r\n"));
    }
    t.advance(text.as_bytes());
    let t = Arc::new(Mutex::new(t));
    let store = on_store(&state);
    store.window_panes(WindowId(1), id(1), vec![pane(&store, 1, &t)]);
    let path = file(&state, id(1), 1);
    eventually("the file", || path.exists());
    settled(&store);
    let (back, _) = files::decode(&fs::read(&path).unwrap(), id(1), 1).unwrap();
    assert!(
        back.primary.history.len() <= crate::restore::RESTORED_ROWS_MAX,
        "{}",
        back.primary.history.len()
    );
    assert!(fs::metadata(&path).unwrap().len() <= FILE_MAX as u64);
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn a_link_at_a_name_is_replaced_on_write_and_never_read() {
    let state = scratch("links");
    let store = on_store(&state);
    let outside = state.join("outside");
    plant(&outside, b"not to be touched");
    fs::create_dir_all(text_dir(&state)).unwrap();
    fs::set_permissions(text_dir(&state), fs::Permissions::from_mode(0o700)).unwrap();
    let path = file(&state, id(1), 5);
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    // A read through the link is refused and the link removed.
    store.restoring(true, &state, &[&document(id(1), vec![plain(&[5])])]);
    assert!(store.take(&plain(&[5]), 5).is_empty());
    assert!(fs::symlink_metadata(&path).is_err(), "the link went");
    assert_eq!(fs::read(&outside).unwrap(), b"not to be touched");
    // A write replaces a planted link, never its target.
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    let t = term("mine\r\n");
    store.window_panes(WindowId(1), id(1), vec![pane(&store, 5, &t)]);
    eventually("the file", || {
        fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file())
    });
    settled(&store);
    assert_eq!(fs::read(&outside).unwrap(), b"not to be touched");
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn a_folder_that_is_a_link_or_open_to_others_is_not_used() {
    let state = scratch("folder");
    let elsewhere = state.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, text_dir(&state)).unwrap();
    assert!(files::folder(&state, true).is_err());
    let store = on_store(&state);
    let t = term("x\r\n");
    store.window_panes(WindowId(1), id(1), vec![pane(&store, 1, &t)]);
    settled(&store);
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    fs::remove_file(text_dir(&state)).unwrap();
    fs::create_dir(text_dir(&state)).unwrap();
    fs::set_permissions(text_dir(&state), fs::Permissions::from_mode(0o750)).unwrap();
    assert!(files::folder(&state, true).is_err());
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn the_folder_is_kept_within_its_total_bounds_oldest_first() {
    let state = scratch("bounds");
    let dir = files::folder(&state, true).unwrap().unwrap();
    let base = SystemTime::now() - Duration::from_secs(10_000);
    let make = |n: u64, len: u64| {
        let p = dir.join(files::name(id(1), n));
        let f = fs::File::create(&p).unwrap();
        f.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        // Sparse: no data is written.
        f.set_len(len).unwrap();
        f.set_modified(base + Duration::from_secs(n)).unwrap();
        p
    };
    // Bytes: three files of 60 MiB; the newest is the one just written.
    let a = make(1, 60 << 20);
    let b = make(2, 60 << 20);
    let c = make(3, 60 << 20);
    files::bound(&dir, &files::name(id(1), 1)).unwrap();
    assert!(a.exists(), "the file just written is never removed");
    assert!(!b.exists(), "the oldest other file goes first");
    assert!(c.exists());
    fs::remove_file(&a).unwrap();
    fs::remove_file(&c).unwrap();
    // Count: one more than the bound.
    for n in 0..=MAX_FILES as u64 {
        make(n + 10, 1);
    }
    files::bound(&dir, &files::name(id(1), MAX_FILES as u64 + 10)).unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), MAX_FILES);
    assert!(
        !dir.join(files::name(id(1), 10)).exists(),
        "the oldest went"
    );
    let _ = fs::remove_dir_all(&state);
}

// ------------------------------------------------------------ removing

#[test]
fn a_closed_pane_or_window_loses_its_file_unless_the_application_quits() {
    let state = scratch("remove");
    let store = on_store(&state);
    let (t1, t2, t3) = (term("a\r\n"), term("b\r\n"), term("c\r\n"));
    store.window_panes(
        WindowId(1),
        id(1),
        vec![pane(&store, 1, &t1), pane(&store, 2, &t2)],
    );
    store.window_panes(WindowId(2), id(1), vec![pane(&store, 3, &t3)]);
    for p in [1, 2, 3] {
        eventually("the files", || file(&state, id(1), p).exists());
    }
    settled(&store);
    // Pane 2 closed by hand: it leaves its window's report.
    store.window_panes(WindowId(1), id(1), vec![pane(&store, 1, &t1)]);
    eventually("pane 2's file goes", || !file(&state, id(1), 2).exists());
    // A pane that moved to another window keeps its file.
    store.window_panes(
        WindowId(2),
        id(1),
        vec![pane(&store, 3, &t3), pane(&store, 1, &t1)],
    );
    store.window_panes(WindowId(1), id(1), Vec::new());
    settled(&store);
    assert!(file(&state, id(1), 1).exists());
    // While quitting, a closed window keeps its files...
    store.quitting();
    store.window_closed(WindowId(2));
    settled(&store);
    assert!(file(&state, id(1), 1).exists() && file(&state, id(1), 3).exists());
    // ...until the quit stops: then they go.
    store.quit_stopped();
    eventually("the closed window's files go", || {
        !file(&state, id(1), 1).exists() && !file(&state, id(1), 3).exists()
    });
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn a_quit_saves_every_changed_pane_at_once_even_after_its_window_closed() {
    let state = scratch("quit");
    let store = on_store(&state);
    let t1 = term("first\r\n");
    let p1 = pane(&store, 1, &t1);
    let mark = Arc::clone(&p1.mark);
    store.window_panes(WindowId(1), id(1), vec![p1]);
    let path = file(&state, id(1), 1);
    eventually("the file", || path.exists());
    settled(&store);
    t1.lock().unwrap().advance(b"second line\r\n");
    mark.mark();
    store.quitting();
    // The window closes and drops its pane: the store holds the engine.
    store.window_closed(WindowId(1));
    drop(t1);
    store.shutdown();
    let (back, _) = files::decode(&fs::read(&path).unwrap(), id(1), 1).unwrap();
    let t = Terminal::restore_state(&back, Config::default()).unwrap();
    let rows = String::from_utf8(crate::restore::styled_rows(&t, 100)).unwrap();
    assert!(rows.contains("second line"), "{rows:?}");
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn turning_off_removes_every_file_and_so_does_a_start_with_it_off() {
    let state = scratch("off");
    plant(&file(&state, id(9), 1), b"left from another run");
    plant(&text_dir(&state).join(".x.0000000000000000.tmp"), b"tmp");
    plant(&text_dir(&state).join("not-ours.txt"), b"left alone");
    // A start with the setting off.
    let start = KeptText::new();
    start.set_on(false, &state);
    eventually("the start removes the files", || {
        !file(&state, id(9), 1).exists()
    });
    eventually("the thread ends", || !start.with_state(|s| s.thread));
    assert!(text_dir(&state).join("not-ours.txt").exists());
    // On, then turned off by a reload.
    let store = on_store(&state);
    let t = term("x\r\n");
    store.window_panes(WindowId(1), id(1), vec![pane(&store, 1, &t)]);
    eventually("the file", || file(&state, id(1), 1).exists());
    plant(&file(&state, id(8), 4), b"another process's");
    store.set_on(false, &state);
    eventually("every file goes", || {
        !file(&state, id(1), 1).exists() && !file(&state, id(8), 4).exists()
    });
    assert!(!store.is_on());
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn the_sweep_keeps_only_files_a_record_names() {
    let state = scratch("sweep");
    // Records: process 2 names pane 1 of a plain window.
    write_record(&state, &document(id(2), vec![plain(&[1])]));
    let old = SystemTime::now() - YOUNG - Duration::from_secs(5);
    let aged = |p: PathBuf| {
        plant(&p, b"x");
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
        p
    };
    let named = aged(file(&state, id(2), 1));
    let unnamed_old = aged(file(&state, id(2), 9));
    let no_record = aged(file(&state, id(3), 1));
    let young = file(&state, id(2), 10);
    plant(&young, b"x");
    let mine = aged(file(&state, id(4), 1));
    let tmp_old = text_dir(&state).join(".y.1111111111111111.tmp");
    plant(&tmp_old, b"x");
    fs::File::options()
        .write(true)
        .open(&tmp_old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(2 * 60 * 60))
        .unwrap();
    let store = KeptText::new();
    store.with_state_mut(|s| s.instance = Some(id(4)));
    store.set_on(true, &state);
    settled(&store);
    assert!(named.exists(), "a file its record names stays");
    assert!(
        !unnamed_old.exists(),
        "a pane its record does not name goes"
    );
    assert!(!no_record.exists(), "a file with no record goes");
    assert!(young.exists(), "a young file of a record that exists stays");
    assert!(mine.exists(), "this process's files stay");
    assert!(!tmp_old.exists(), "an old temporary file goes");
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn stopping_the_record_or_a_new_id_removes_this_processes_old_files() {
    let state = scratch("instance");
    let store = on_store(&state);
    let t = term("x\r\n");
    store.window_panes(WindowId(1), id(1), vec![pane(&store, 1, &t)]);
    eventually("the file", || file(&state, id(1), 1).exists());
    settled(&store);
    // The record starts again under a new id: the pane is saved again.
    store.window_panes(WindowId(1), id(2), vec![pane(&store, 1, &t)]);
    eventually("saved under the new id", || {
        file(&state, id(2), 1).exists() && !file(&state, id(1), 1).exists()
    });
    settled(&store);
    store.recording_stopped();
    eventually("this process's files go", || {
        !file(&state, id(2), 1).exists()
    });
    let _ = fs::remove_dir_all(&state);
}

// ----------------------------------------------------------- restoring

#[test]
fn a_restored_pane_shows_its_rows_and_the_dim_line_and_the_file_goes() {
    let state = scratch("take");
    let record = plain(&[4, 5]);
    plant(
        &file(&state, id(1), 4),
        &encoded(
            id(1),
            4,
            "kept line\r\n",
            window_registry::now_ms() - 120_000,
        ),
    );
    let store = KeptText::new();
    store.restoring(true, &state, &[&document(id(1), vec![record.clone()])]);
    let out = String::from_utf8(store.take(&record, 4)).unwrap();
    assert!(out.contains("kept line"), "{out:?}");
    assert!(
        out.ends_with("\x1b[2m--- restored scrollback, saved 2 min ago ---\x1b[m\r\n"),
        "{out:?}"
    );
    assert!(!file(&state, id(1), 4).exists(), "a taken file goes");
    // A pane with no file shows nothing.
    assert!(store.take(&record, 5).is_empty());
    // With the setting off nothing is shown, and the file stays for the
    // start's clean-up.
    plant(&file(&state, id(1), 5), &encoded(id(1), 5, "x\r\n", 0));
    let off = KeptText::new();
    off.restoring(false, &state, &[&document(id(1), vec![record.clone()])]);
    assert!(off.take(&record, 5).is_empty());
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn a_window_equal_in_two_records_gets_no_text() {
    let state = scratch("twice");
    let record = plain(&[1]);
    plant(&file(&state, id(1), 1), &encoded(id(1), 1, "one\r\n", 0));
    plant(&file(&state, id(2), 1), &encoded(id(2), 1, "two\r\n", 0));
    let store = KeptText::new();
    store.restoring(
        true,
        &state,
        &[
            &document(id(1), vec![record.clone()]),
            &document(id(2), vec![record.clone()]),
        ],
    );
    assert!(store.take(&record, 1).is_empty());
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn a_damaged_file_is_skipped_and_removed() {
    let state = scratch("damaged");
    let record = plain(&[1]);
    let store = KeptText::new();
    store.restoring(true, &state, &[&document(id(1), vec![record.clone()])]);
    let good = encoded(id(1), 1, "fine\r\n", 0);
    let mut wrong_hash = good.clone();
    let last = wrong_hash.len() - 1;
    wrong_hash[last] ^= 0xff;
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("truncated", good[..good.len() / 2].to_vec()),
        ("wrong hash", wrong_hash),
        ("another pane's", encoded(id(1), 2, "other\r\n", 0)),
        ("another process's", encoded(id(7), 1, "other\r\n", 0)),
        ("not a file at all", b"\x1b]52;c;aGk=\x07".to_vec()),
        ("empty", Vec::new()),
    ];
    let path = file(&state, id(1), 1);
    for (what, bytes) in cases {
        plant(&path, &bytes);
        assert!(store.take(&record, 1).is_empty(), "{what}");
        assert!(!path.exists(), "{what}: removed");
    }
    // Oversized (sparse: nothing is written).
    plant(&path, b"");
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(FILE_MAX as u64 + 1)
        .unwrap();
    assert!(store.take(&record, 1).is_empty(), "oversized");
    assert!(!path.exists());
    // Open to others.
    plant(&path, &good);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.take(&record, 1).is_empty(), "mode 0644");
    // The same bytes, private, are shown.
    plant(&path, &good);
    assert!(!store.take(&record, 1).is_empty());
    let _ = fs::remove_dir_all(&state);
}

/// A saved state that carries a title, a link and an unfinished clipboard
/// request in its parser: what reaches the new pane is text and SGR only,
/// and parsing it changes no title, answers nothing and leaves the parser
/// ready for the program's own output.
#[test]
fn a_hostile_file_cannot_make_the_new_pane_act() {
    let state = scratch("hostile");
    let record = plain(&[1]);
    let t = term(
        "\x1b]2;owned title\x07\x1b]8;;https://evil.example/\x07visible line\x1b]8;;\x07\r\n\
         \x1b[31mred\x1b[m\x1b]52;c;aGVsbG8=",
    );
    let bytes = {
        let t = t.lock().unwrap();
        let mut s = t.save_state(&SaveOptions { history_rows: None });
        s.title_stack = vec![("\x1b]52;c;eA==\x07".into(), "x".into())];
        crabitty_session_proto::scrollback_file::encode_scrollback(
            wire::SessionId(files::session_of(id(1))),
            wire::PaneId(1),
            0,
            &s,
            &t.engine_params(),
        )
        .unwrap()
    };
    plant(&file(&state, id(1), 1), &bytes);
    let store = KeptText::new();
    store.restoring(true, &state, &[&document(id(1), vec![record.clone()])]);
    let out = store.take(&record, 1);
    let text = String::from_utf8(out.clone()).unwrap();
    assert!(text.contains("visible line"), "{text:?}");
    assert!(!text.contains("evil.example") && !text.contains("owned title"));
    // Only CSI ... m, CR and LF besides printable text.
    let mut i = 0;
    while i < out.len() {
        match out[i] {
            0x1b => {
                assert_eq!(out.get(i + 1), Some(&b'['), "{text:?}");
                let end = out[i + 2..]
                    .iter()
                    .position(|b| !(b.is_ascii_digit() || *b == b';' || *b == b':'))
                    .map(|p| i + 2 + p)
                    .unwrap();
                assert_eq!(out[end], b'm', "{text:?}");
                i = end + 1;
            }
            b'\r' | b'\n' => i += 1,
            b => {
                assert!(b >= 0x20 && b != 0x7f, "{b:#x} in {text:?}");
                i += 1;
            }
        }
    }
    // Parsed by a fresh engine, as the new pane parses it.
    let mut fresh = Terminal::new(Config {
        size: Size::new(40, 6),
        ..Config::default()
    });
    let title = fresh.title().to_owned();
    fresh.advance(&out);
    fresh.advance(b"after");
    assert_eq!(fresh.title(), title);
    let mut replies = Vec::new();
    fresh.take_replies(&mut replies);
    assert!(replies.is_empty(), "{replies:?}");
    let rows = String::from_utf8(crate::restore::styled_rows(&fresh, 100)).unwrap();
    assert!(rows.contains("after"), "the parser is ready: {rows:?}");
    let _ = fs::remove_dir_all(&state);
}
