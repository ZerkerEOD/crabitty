//! Layout trust: the store of trusted files, the text shown before a file
//! is trusted, and the list of the user's own layouts.
//!
//! Every folder is a fresh one under Cargo's temporary folder and is
//! handed in; nothing here reads the home, configuration or state folder
//! of whoever runs the tests, or the environment.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use common::TempDir;
use crabitty_config::layout::{
    self, LayoutKind, LayoutSource, LayoutSummary, TRUST_QUESTION, check_summary, is_never_raw,
    list_user_layouts, parse_layout, read_layout_file, trust_prompt, trust_summary,
    user_layout_path,
};
use crabitty_config::layout_trust::{
    LOCK_FILE, LOCK_WAIT, MAX_RECORDS, Refusal, TrustError, TrustKey, TrustStore, hex, sha256,
};

const FILE: &[u8] = b"version = 1\n[[window]]\n";

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

// ---- the store ----

#[test]
fn a_file_is_trusted_at_its_path_with_its_bytes_and_nothing_else() {
    let dir = TempDir::new("trust-basic");
    let store = TrustStore::new(dir.path());
    assert_eq!(store.path(), dir.join("layout-trust"));
    let here = Path::new("/work/proj/dev.toml");
    let key = TrustKey::new(here, FILE);
    assert_eq!(key.file_hash, sha256(FILE));
    assert_eq!(key.path, "/work/proj/dev.toml");

    // Nothing is trusted before anything is written, and asking creates
    // nothing.
    assert_eq!(store.is_trusted(&key), Ok(false));
    assert_eq!(store.list(), Ok(Vec::new()));
    assert!(names_in(dir.path()).is_empty());

    store.trust(&key, 1_700_000_000).unwrap();
    assert_eq!(store.is_trusted(&key), Ok(true));

    // The same bytes at another path.
    let elsewhere = TrustKey::new(Path::new("/work/other/dev.toml"), FILE);
    assert_eq!(elsewhere.file_hash, key.file_hash);
    assert_eq!(store.is_trusted(&elsewhere), Ok(false));

    // One byte changed at the same path.
    let mut changed = FILE.to_vec();
    changed[10] ^= 1;
    let edited = TrustKey::new(here, &changed);
    assert_eq!(edited.path_hash, key.path_hash);
    assert_eq!(store.is_trusted(&edited), Ok(false));
    // One byte more.
    let mut longer = FILE.to_vec();
    longer.push(b'\n');
    assert_eq!(store.is_trusted(&TrustKey::new(here, &longer)), Ok(false));

    let records = store.list().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].path, "/work/proj/dev.toml");
    assert_eq!(records[0].time, 1_700_000_000);
    assert_eq!(records[0].file_hash, sha256(FILE));
    assert_eq!(records[0].path_hash, sha256(b"/work/proj/dev.toml"));

    // The store is private, and no temporary file is left beside it:
    // only the empty private file a change holds its lock on.
    assert_eq!(mode_of(store.path()), 0o600);
    assert_eq!(names_in(dir.path()), [LOCK_FILE, "layout-trust"]);
    assert_eq!(mode_of(&dir.join(LOCK_FILE)), 0o600);
    assert_eq!(std::fs::read(dir.join(LOCK_FILE)).unwrap(), b"");
}

#[test]
fn trusting_a_changed_file_replaces_its_record() {
    let dir = TempDir::new("trust-replace");
    let store = TrustStore::new(dir.path());
    let here = Path::new("/work/proj/dev.toml");
    let old = TrustKey::new(here, FILE);
    let new = TrustKey::new(here, b"version = 1\n[[window]]\nfocus = true\n");
    store.trust(&old, 1).unwrap();
    store.trust(&new, 2).unwrap();
    assert_eq!(store.is_trusted(&old), Ok(false));
    assert_eq!(store.is_trusted(&new), Ok(true));
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn forgetting_one_file_or_all() {
    let dir = TempDir::new("trust-forget");
    let store = TrustStore::new(dir.path());
    let a = Path::new("/work/a.toml");
    let b = Path::new("/work/b.toml");
    assert_eq!(store.forget(a), Ok(false), "no store yet");
    assert_eq!(store.forget_all(), Ok(false));
    assert!(
        names_in(dir.path()).is_empty(),
        "nothing to forget makes nothing"
    );
    store.trust(&TrustKey::new(a, FILE), 1).unwrap();
    store.trust(&TrustKey::new(b, FILE), 2).unwrap();

    assert_eq!(store.forget(a), Ok(true));
    assert_eq!(store.forget(a), Ok(false), "already forgotten");
    assert_eq!(store.is_trusted(&TrustKey::new(a, FILE)), Ok(false));
    assert_eq!(store.is_trusted(&TrustKey::new(b, FILE)), Ok(true));
    assert_eq!(mode_of(store.path()), 0o600);

    assert_eq!(store.forget_all(), Ok(true));
    assert_eq!(store.is_trusted(&TrustKey::new(b, FILE)), Ok(false));
    assert_eq!(names_in(dir.path()), [LOCK_FILE]);
}

#[test]
fn the_257th_record_drops_the_oldest() {
    let dir = TempDir::new("trust-full");
    let store = TrustStore::new(dir.path());
    let key = |n: usize| TrustKey::new(Path::new(&format!("/work/{n}/dev.toml")), FILE);
    for n in 0..MAX_RECORDS {
        store.trust(&key(n), n as u64).unwrap();
    }
    assert_eq!(store.list().unwrap().len(), 256);
    assert_eq!(store.is_trusted(&key(0)), Ok(true));

    store.trust(&key(256), 256).unwrap();
    let records = store.list().unwrap();
    assert_eq!(records.len(), 256);
    assert_eq!(store.is_trusted(&key(0)), Ok(false), "the oldest went");
    assert_eq!(store.is_trusted(&key(1)), Ok(true));
    assert_eq!(store.is_trusted(&key(256)), Ok(true));
    assert_eq!(records[0].path, "/work/1/dev.toml");
    assert_eq!(records[255].path, "/work/256/dev.toml");

    // Trusting a file again makes it the newest, so it outlives others.
    store.trust(&key(1), 300).unwrap();
    store.trust(&key(257), 301).unwrap();
    assert_eq!(store.is_trusted(&key(1)), Ok(true));
    assert_eq!(store.is_trusted(&key(2)), Ok(false));
    assert_eq!(store.list().unwrap().len(), 256);
}

/// Several changes at the same moment: each reads the store, adds its
/// record and writes the store back, so without the lock a change would
/// write over another's. Every handle has its own open lock file, as
/// separate processes have.
#[test]
fn changes_at_the_same_moment_all_leave_their_record() {
    let dir = TempDir::new("trust-race");
    let (threads, each) = (8, 16);
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let state = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let store = TrustStore::new(&state);
                for n in 0..each {
                    let path = format!("/work/{t}/{n}.toml");
                    store
                        .trust(&TrustKey::new(Path::new(&path), FILE), 1)
                        .unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    let store = TrustStore::new(dir.path());
    let records = store.list().unwrap();
    assert_eq!(records.len(), threads * each);
    for t in 0..threads {
        for n in 0..each {
            let path = format!("/work/{t}/{n}.toml");
            assert!(records.iter().any(|r| r.path == path), "{path} was lost");
        }
    }
    // Forgetting at the same moment loses nothing either.
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let state = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let store = TrustStore::new(&state);
                for n in 0..each {
                    let path = format!("/work/{t}/{n}.toml");
                    assert_eq!(store.forget(Path::new(&path)), Ok(true));
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(store.list(), Ok(Vec::new()));
}

/// While another process holds the lock, a change waits, then gives up
/// and changes nothing; reading never waits; forgetting everything still
/// removes the store.
#[test]
fn a_held_lock_refuses_a_change_and_nothing_else() {
    let dir = TempDir::new("trust-busy");
    let store = TrustStore::new(dir.path());
    let a = TrustKey::new(Path::new("/work/a.toml"), FILE);
    let b = TrustKey::new(Path::new("/work/b.toml"), FILE);
    store.trust(&a, 1).unwrap();
    let bytes = std::fs::read(store.path()).unwrap();

    let held = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join(LOCK_FILE))
        .unwrap();
    held.lock().unwrap();
    let before = std::time::Instant::now();
    assert_eq!(store.trust(&b, 2), Err(TrustError::Busy));
    assert!(before.elapsed() >= LOCK_WAIT);
    assert_eq!(
        store.forget(Path::new("/work/a.toml")),
        Err(TrustError::Busy)
    );
    assert_eq!(std::fs::read(store.path()).unwrap(), bytes);
    assert_eq!(store.is_trusted(&a), Ok(true));
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(
        TrustError::Busy.to_string(),
        "another program is changing the list of trusted layout files; nothing was changed"
    );
    assert_eq!(store.forget_all(), Ok(true));
    assert_eq!(store.is_trusted(&a), Ok(false));

    // Let go, a change goes through again.
    drop(held);
    store.trust(&b, 3).unwrap();
    assert_eq!(store.is_trusted(&b), Ok(true));
}

/// A link under the lock's name is not followed, and the change is
/// refused without writing anything.
#[test]
fn a_linked_lock_file_is_refused() {
    let dir = TempDir::new("trust-lock-link");
    let state = dir.join("state");
    std::fs::create_dir(&state).unwrap();
    let target = dir.join("target");
    std::fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, state.join(LOCK_FILE)).unwrap();
    let store = TrustStore::new(&state);
    let key = TrustKey::new(Path::new("/work/a.toml"), FILE);
    assert!(matches!(
        store.trust(&key, 1),
        Err(TrustError::Io { what, .. }) if what == "lock the list of trusted layout files"
    ));
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    assert_eq!(names_in(&state), [LOCK_FILE]);
}

#[test]
fn a_store_others_can_read_is_refused_and_left_alone() {
    let dir = TempDir::new("trust-mode");
    let store = TrustStore::new(dir.path());
    let key = TrustKey::new(Path::new("/work/proj/dev.toml"), FILE);
    store.trust(&key, 1).unwrap();
    let bytes = std::fs::read(store.path()).unwrap();
    for mode in [0o644, 0o640, 0o604, 0o660, 0o602, 0o610, 0o601] {
        set_mode(store.path(), mode);
        let refused = Some(TrustError::Refused(Refusal::Mode));
        assert_eq!(store.is_trusted(&key).err(), refused, "{mode:o}");
        assert_eq!(store.list().err(), refused, "{mode:o}");
        assert_eq!(store.trust(&key, 2).err(), refused, "{mode:o}");
        assert_eq!(
            store.forget(Path::new("/work/proj/dev.toml")).err(),
            refused
        );
        // Refused, never repaired: the same bytes under the same mode.
        assert_eq!(mode_of(store.path()), mode);
        assert_eq!(std::fs::read(store.path()).unwrap(), bytes);
        assert_eq!(names_in(dir.path()), [LOCK_FILE, "layout-trust"]);
    }
    assert_eq!(
        TrustError::Refused(Refusal::Mode).to_string(),
        "the list of trusted layout files was not used: other users can read or write it"
    );
    // Owner-only modes are fine, read-only too.
    for mode in [0o600, 0o400] {
        set_mode(store.path(), mode);
        assert_eq!(store.is_trusted(&key), Ok(true), "{mode:o}");
    }
    // Forgetting everything is the way out of a refused store.
    set_mode(store.path(), 0o644);
    assert_eq!(store.forget_all(), Ok(true));
    assert_eq!(store.is_trusted(&key), Ok(false));
    store.trust(&key, 3).unwrap();
    assert_eq!(mode_of(store.path()), 0o600);
}

#[test]
fn a_symlinked_store_is_refused_and_its_target_untouched() {
    let dir = TempDir::new("trust-link");
    let real = TrustStore::new(&dir.join("real"));
    let key = TrustKey::new(Path::new("/work/proj/dev.toml"), FILE);
    real.trust(&key, 1).unwrap();
    let bytes = std::fs::read(real.path()).unwrap();

    // A link to a store that would pass every other check.
    let state = dir.join("state");
    std::fs::create_dir(&state).unwrap();
    let store = TrustStore::new(&state);
    std::os::unix::fs::symlink(real.path(), store.path()).unwrap();
    let refused = Some(TrustError::Refused(Refusal::NotAFile));
    assert_eq!(store.is_trusted(&key).err(), refused);
    assert_eq!(store.trust(&key, 2).err(), refused);
    assert_eq!(
        store.forget(Path::new("/work/proj/dev.toml")).err(),
        refused
    );
    assert!(
        std::fs::symlink_metadata(store.path())
            .unwrap()
            .is_symlink()
    );
    assert_eq!(std::fs::read(real.path()).unwrap(), bytes);

    // A link to nothing is refused too: it is not "no store".
    std::fs::remove_file(store.path()).unwrap();
    std::os::unix::fs::symlink(dir.join("missing"), store.path()).unwrap();
    assert_eq!(store.is_trusted(&key).err(), refused);
    assert_eq!(store.trust(&key, 2).err(), refused);
    assert!(
        !dir.join("missing").exists(),
        "nothing was written through it"
    );

    // Forgetting everything removes the link, never the file behind it.
    std::fs::remove_file(store.path()).unwrap();
    std::os::unix::fs::symlink(real.path(), store.path()).unwrap();
    assert_eq!(store.forget_all(), Ok(true));
    assert!(std::fs::symlink_metadata(store.path()).is_err());
    assert_eq!(std::fs::read(real.path()).unwrap(), bytes);
    assert_eq!(real.is_trusted(&key), Ok(true));

    // A folder under the store's name.
    std::fs::create_dir(store.path()).unwrap();
    assert_eq!(store.is_trusted(&key).err(), refused);
    assert_eq!(store.trust(&key, 2).err(), refused);
}

#[test]
fn a_store_that_is_not_what_was_written_is_refused() {
    let dir = TempDir::new("trust-damaged");
    let store = TrustStore::new(dir.path());
    let key = TrustKey::new(Path::new("/work/proj/dev.toml"), FILE);
    store.trust(&key, 1).unwrap();
    let good = std::fs::read(store.path()).unwrap();
    let put = |bytes: &[u8]| {
        std::fs::write(store.path(), bytes).unwrap();
        set_mode(store.path(), 0o600);
    };
    let damaged = Some(TrustError::Refused(Refusal::Damaged));

    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 1;
    let mut longer = good.clone();
    longer.push(0);
    for bytes in [
        &b""[..],
        &b"not a store"[..],
        &good[..good.len() - 1],
        &good[..40],
        &flipped,
        &longer,
    ] {
        put(bytes);
        assert_eq!(store.is_trusted(&key).err(), damaged);
        assert_eq!(store.trust(&key, 2).err(), damaged);
        assert_eq!(std::fs::read(store.path()).unwrap(), bytes, "left as it is");
    }

    // Larger than any store can be: refused by its size, not read.
    put(&vec![0u8; 2 * 1024 * 1024]);
    assert_eq!(
        store.is_trusted(&key),
        Err(TrustError::Refused(Refusal::TooLarge))
    );

    put(&good);
    assert_eq!(store.is_trusted(&key), Ok(true));
}

#[test]
fn the_state_folder_is_made_when_it_is_missing() {
    let dir = TempDir::new("trust-mkdir");
    let state = dir.join("a/b/state");
    let store = TrustStore::new(&state);
    let key = TrustKey::new(Path::new("/work/proj/dev.toml"), FILE);
    assert_eq!(store.is_trusted(&key), Ok(false));
    assert!(!state.exists(), "reading makes nothing");
    store.trust(&key, 1).unwrap();
    assert_eq!(store.is_trusted(&key), Ok(true));
    assert_eq!(mode_of(&state) & 0o077, 0);
}

#[test]
fn a_long_or_odd_path_is_hashed_whole_and_listed_cut() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = TempDir::new("trust-path");
    let store = TrustStore::new(dir.path());
    let long = PathBuf::from(format!("/{}/a.toml", "d".repeat(5000)));
    let other = PathBuf::from(format!("/{}/b.toml", "d".repeat(5000)));
    store.trust(&TrustKey::new(&long, FILE), 1).unwrap();
    assert_eq!(store.is_trusted(&TrustKey::new(&long, FILE)), Ok(true));
    assert_eq!(store.is_trusted(&TrustKey::new(&other, FILE)), Ok(false));
    assert_eq!(store.list().unwrap()[0].path.len(), 4096);

    // A path that is not text is still one path, told from its neighbour.
    let odd = Path::new(std::ffi::OsStr::from_bytes(b"/work/\xff/dev.toml"));
    let near = Path::new(std::ffi::OsStr::from_bytes(b"/work/\xfe/dev.toml"));
    store.trust(&TrustKey::new(odd, FILE), 2).unwrap();
    assert_eq!(store.is_trusted(&TrustKey::new(odd, FILE)), Ok(true));
    assert_eq!(store.is_trusted(&TrustKey::new(near, FILE)), Ok(false));
    assert_eq!(store.list().unwrap()[1].path, "/work/\u{fffd}/dev.toml");
}

// ---- the text shown before a file is trusted ----

const PROJECT: &str = r#"version = 1
[[window]]
session = "api"
profile = "default"
cwd = "."
workspace = 2
[[window.tab]]
[[window.tab.pane]]
run = ["just", "watch"]
[[window.tab.pane]]
split = "right"
run = ["./scripts/serve", "--port", "8080"]
[[window.tab.pane]]
split = "down"
[[window]]
workspace = "3"
monitor = "DP-1"
state = "maximized"
cwd = "."
[[window.tab]]
[[window.tab.pane]]
[[window.tab.pane]]
split = "down"
profile = "logs"
"#;

fn project(text: &str) -> layout::Layout {
    let source = LayoutSource {
        kind: LayoutKind::Project,
        file: Path::new("dev-layout.toml"),
        folder: Path::new("/work/proj"),
        home: Path::new("/home/u"),
    };
    match parse_layout(text.as_bytes(), &source) {
        Ok(parsed) => parsed.layout,
        Err(errors) => panic!("{errors:#?}"),
    }
}

/// A made-up `PATH`: `just` and `top` exist, nothing else does.
fn find(name: &str) -> Option<PathBuf> {
    match name {
        "just" => Some(PathBuf::from("/usr/bin/just")),
        "top" => Some(PathBuf::from("/usr/bin/top")),
        _ => None,
    }
}

#[test]
fn the_trust_text_says_everything_the_file_would_do() {
    let hash = sha256(PROJECT.as_bytes());
    let file = Path::new("/work/proj/dev-layout.toml");
    let text = trust_summary(file, &hash, &project(PROJECT), &find);
    let expected = format!(
        "Layout file  /work/proj/dev-layout.toml\n\
         SHA-256      {}\n\
         This file is not one of your own layouts. If you trust it, applying it will:\n\
         \n\
         \x20 open 2 windows with 5 panes\n\
         \x20 create session \"api\"\n\
         \x20 start 2 programs:\n\
         \x20   1. \"just\" \"watch\"  (found: /usr/bin/just)\n\
         \x20      in /work/proj  profile \"default\"\n\
         \x20   2. \"./scripts/serve\" \"--port\" \"8080\"  (is: /work/proj/scripts/serve)\n\
         \x20      in /work/proj  profile \"default\"\n\
         \x20 open shells in:\n\
         \x20   /work/proj  (3 panes)\n\
         \x20 use profiles: \"default\", \"logs\"\n\
         \x20 place windows on workspaces: \"2\", \"3\"\n\
         \x20 place windows on monitors: \"DP-1\"\n\
         \x20 show windows: maximized\n\
         \n\
         Nothing else is run. If the file changes you are asked again.\n",
        hex(&hash)
    );
    assert_eq!(text, expected);
    assert_eq!(hex(&hash).len(), 64);
}

/// A check of a file that needs trust is the trust text, byte for byte;
/// one of the user's own layouts has the same list between sentences
/// that do not speak of trust.
#[test]
fn the_check_text_is_the_trust_text_or_says_the_layout_is_your_own() {
    let hash = sha256(PROJECT.as_bytes());
    let file = Path::new("/work/proj/dev-layout.toml");
    let layout = project(PROJECT);
    let trust = trust_summary(file, &hash, &layout, &find);
    assert_eq!(
        check_summary(LayoutKind::Project, file, &hash, &layout, &find),
        trust
    );
    let own = check_summary(LayoutKind::User, file, &hash, &layout, &find);
    let theirs: Vec<&str> = trust.lines().collect();
    let mine: Vec<&str> = own.lines().collect();
    assert_eq!(mine.len(), theirs.len());
    let last = theirs.len() - 1;
    for (n, (own_line, trust_line)) in mine.iter().zip(&theirs).enumerate() {
        match n {
            2 => assert_eq!(
                *own_line,
                "This file is one of your own layouts. Applying it will:"
            ),
            n if n == last => assert_eq!(*own_line, "Nothing else is run."),
            _ => assert_eq!(own_line, trust_line, "line {n}"),
        }
    }
    assert!(own.ends_with("\n\nNothing else is run.\n"));
    assert!(!own.contains("trust") && !own.contains("asked"));
}

#[test]
fn the_prompt_is_the_check_text_and_then_the_question() {
    let hash = sha256(PROJECT.as_bytes());
    let file = Path::new("/work/proj/dev-layout.toml");
    let layout = project(PROJECT);
    let check = trust_summary(file, &hash, &layout, &find);
    let prompt = trust_prompt(file, &hash, &layout, &find);
    assert_eq!(TRUST_QUESTION, "Type yes to trust this file: ");
    assert_eq!(prompt, format!("{check}{TRUST_QUESTION}"));
    assert_eq!(prompt.strip_suffix(TRUST_QUESTION), Some(check.as_str()));
    // The same input gives the same bytes every time.
    assert_eq!(check, trust_summary(file, &hash, &layout, &find));
}

#[test]
fn the_smallest_file_and_the_other_cases_read_plainly() {
    let hash = [0u8; 32];
    let file = Path::new("/work/proj/dev-layout.toml");
    let body = |text: &str| {
        let all = trust_summary(file, &hash, &project(text), &find);
        let start = all.find("\n\n").unwrap() + 2;
        let end = all.rfind("\n\n").unwrap() + 1;
        all[start..end].to_owned()
    };
    assert_eq!(
        body("version = 1\n[[window]]\n"),
        "  open 1 window with 1 pane\n  open shells in:\n    the default folder  (1 pane)\n"
    );
    assert_eq!(
        body(
            "version = 1\n[[window]]\nsession = \"a\"\nif_exists = \"fail\"\n\
             [[window]]\nsession = \"b\"\nif_exists = \"new\"\nstate = \"fullscreen\"\n\
             [[window]]\nstate = \"normal\"\n"
        ),
        "  open 3 windows with 3 panes\n\
         \x20 create session \"a\" (and stop if it exists already)\n\
         \x20 create session \"b\" (under the next free name if it exists already)\n\
         \x20 open shells in:\n\
         \x20   the default folder  (3 panes)\n\
         \x20 show windows: full screen\n"
    );
    assert_eq!(
        body(
            "version = 1\n[[window]]\n[[window.tab]]\n\
             [[window.tab.pane]]\nrun = [\"nope\"]\n\
             [[window.tab.pane]]\nsplit = \"down\"\nrun = [\"/bin/x y\", \"a b\"]\ncwd = \"/srv/my data\"\n\
             [[window.tab.pane]]\nsplit = \"down\"\nrun = [\"../bin/tool\"]\ncwd = \"sub\"\n\
             [[window.tab.pane]]\nsplit = \"down\"\nrun = [\"bin/tool\"]\n\
             [[window.tab.pane]]\nsplit = \"down\"\nrun = [\"top\"]\nprofile = \"p\"\n"
        ),
        "  open 1 window with 5 panes\n\
         \x20 start 5 programs:\n\
         \x20   1. \"nope\"  (not found on PATH)\n\
         \x20      in the default folder  the default profile\n\
         \x20   2. \"/bin/x y\" \"a b\"  (is: \"/bin/x y\")\n\
         \x20      in \"/srv/my data\"  the default profile\n\
         \x20   3. \"../bin/tool\"  (is: /work/proj/sub/../bin/tool)\n\
         \x20      in /work/proj/sub  the default profile\n\
         \x20   4. \"bin/tool\"  (is: bin/tool in the default folder)\n\
         \x20      in the default folder  the default profile\n\
         \x20   5. \"top\"  (found: /usr/bin/top)\n\
         \x20      in the default folder  profile \"p\"\n\
         \x20 use profiles: \"p\"\n"
    );
}

#[test]
fn nothing_in_the_trust_text_can_hide_or_fake_a_line() {
    // One of each class, in an argument, a folder and a profile name
    // (which may hold format characters, though no controls). A NUL is
    // refused by the parser before it can reach this text.
    let classes = [
        "\\u001b[2J",
        "\\n",
        "\\r",
        "\\u007f",
        "\\u0085",
        "\\u009b",
        "\\u061c",
        "\\u200e",
        "\\u202e",
        "\\u2066",
        "\\u2069",
        "\\u200b",
        "\\u200d",
        "\\u2060",
        "\\ufeff",
        "\\u00ad",
        "\\u0600",
        "\\ufff9",
        "\\U000e0001",
        "\\u2028",
        "\\u2029",
        "\\u00a0",
        "\\u3000",
        "\\\\",
        "\\\"",
    ];
    let hash = [7u8; 32];
    for class in classes {
        let in_name = !class.starts_with("\\u00") || class == "\\u00ad" || class == "\\u00a0";
        let in_name = in_name && !["\\n", "\\r"].contains(&class);
        let in_name = in_name
            && ![
                "\\u061c", "\\u200e", "\\u202e", "\\u2066", "\\u2069", "\\u2028", "\\u2029",
            ]
            .contains(&class);
        let mut text =
            String::from("version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n");
        text.push_str(&format!("run = [\"a{class}b\", \"x{class}\"]\n"));
        text.push_str(&format!("cwd = \"/srv/a{class}b\"\n"));
        if in_name {
            text.push_str(&format!("profile = \"p{class}q\"\n"));
        }
        text.push_str(&format!(
            "[[window.tab.pane]]\nsplit = \"down\"\ncwd = \"/srv/a{class}b\"\n"
        ));
        let layout = project(&text);
        let hostile = |name: &str| Some(PathBuf::from(format!("/bin/{name}\n  start 0 programs")));
        let file = PathBuf::from("/work/proj/dev\u{202e}\n.toml");
        let prompt = trust_prompt(&file, &hash, &layout, &hostile);
        assert!(
            prompt.chars().all(|c| c == '\n' || !is_never_raw(c)),
            "{class}: {prompt}"
        );
        // Every line is one the builder wrote: the lines a value could
        // fake all start with two spaces and a word, and there are as
        // many lines as the shape of the layout gives.
        let expected_lines = 4 + 1 + 3 + 2 + usize::from(in_name) + 3;
        assert_eq!(prompt.lines().count(), expected_lines, "{class}: {prompt}");
        assert_eq!(prompt.matches("start ").count(), 2, "{class}: {prompt}");
        assert!(prompt.contains("Layout file  \"/work/proj/dev\\u{202e}\\u{a}.toml\"\n"));
        assert!(prompt.contains("(found: \"/bin/a"), "{class}: {prompt}");
    }
    // The escaped forms, spelled out for one of them.
    let layout = project(
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n\
         run = [\"ls\", \"a\\u202eb\", \"c\\nd\"]\ncwd = \"/srv/x\\u200by\"\nprofile = \"p\\u200bq\"\n",
    );
    let text = trust_summary(Path::new("/f.toml"), &hash, &layout, &|_| None);
    assert!(text.contains(
        "    1. \"ls\" \"a\\u{202e}b\" \"c\\u{a}d\"  (not found on PATH)\n       \
         in \"/srv/x\\u{200b}y\"  profile \"p\\u{200b}q\"\n"
    ));
    assert!(text.contains("  use profiles: \"p\\u{200b}q\"\n"));
}

// ---- the user's own layouts ----

#[test]
fn own_layouts_are_listed_by_name_with_what_they_hold() {
    let dir = TempDir::new("layouts-list");
    let config = dir.join("config");
    let home = dir.join("home");
    let layouts = config.join("layouts");
    std::fs::create_dir_all(&layouts).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let put = |name: &str, text: &str| std::fs::write(layouts.join(name), text).unwrap();
    put(
        "work.toml",
        "version = 1\n[[window]]\ncwd = \"src\"\n[[window.tab]]\n[[window.tab.pane]]\n\
         run = [\"top\"]\n[[window.tab.pane]]\nsplit = \"down\"\n[[window]]\n",
    );
    put(
        "broken.toml",
        "version = 1\n[[window]]\nstate = \"tiny\"\nnope = 1\n",
    );
    put("a.b_c-1.toml", "version = 1\n[[window]]\n");
    // Not layouts: another ending, a name that is not a layout name, a
    // hidden temporary file, no name at all.
    put("notes.txt", "x");
    put("my layout.toml", "version = 1\n[[window]]\n");
    put("work.toml.bak", "x");
    put(".toml", "x");
    put("é.toml", "x");
    std::fs::create_dir(layouts.join("folder.toml")).unwrap();

    let listed = list_user_layouts(&config, &home).unwrap();
    let names: Vec<&str> = listed.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["a.b_c-1", "broken", "folder", "work"]);
    assert_eq!(listed[3].path, layouts.join("work.toml"));
    assert_eq!(
        listed[3].summary,
        Ok(LayoutSummary {
            windows: 2,
            panes: 3,
            programs: 1
        })
    );
    assert_eq!(
        listed[0].summary,
        Ok(LayoutSummary {
            windows: 1,
            panes: 1,
            programs: 0
        })
    );
    // The first error only, with the file it is in.
    let error = listed[1].summary.as_ref().unwrap_err();
    assert_eq!(error.file, layouts.join("broken.toml"));
    assert_eq!((error.pos.line, error.pos.column), (3, 9));
    assert_eq!(
        error.message,
        "\"state\" must be \"normal\", \"maximized\" or \"fullscreen\""
    );
    let error = listed[2].summary.as_ref().unwrap_err();
    assert_eq!(error.message, "this is not a regular file");

    // In an own layout a relative folder starts at the home folder.
    let bytes = read_layout_file(&listed[3].path).unwrap();
    let source = LayoutSource {
        kind: LayoutKind::User,
        file: &listed[3].path,
        folder: &layouts,
        home: &home,
    };
    let parsed = parse_layout(&bytes, &source).unwrap();
    assert_eq!(
        parsed.layout.windows[0].tabs[0].panes[0].cwd,
        Some(home.join("src"))
    );

    assert_eq!(
        user_layout_path(&config, "work"),
        Some(layouts.join("work.toml"))
    );
    for bad in ["", "../work", "a/b", "my layout", ".toml/x", "é"] {
        assert_eq!(user_layout_path(&config, bad), None, "{bad}");
    }
}

#[test]
fn no_layouts_folder_is_an_empty_list_and_a_big_one_is_cut() {
    let dir = TempDir::new("layouts-many");
    let config = dir.join("config");
    let home = dir.join("home");
    // No configuration folder at all, then one without layouts.
    assert!(list_user_layouts(&config, &home).unwrap().is_empty());
    std::fs::create_dir_all(&config).unwrap();
    assert!(list_user_layouts(&config, &home).unwrap().is_empty());
    assert!(!config.join("layouts").exists(), "listing makes nothing");

    let layouts = config.join("layouts");
    std::fs::create_dir(&layouts).unwrap();
    for n in 0..layout::MAX_LISTED_LAYOUTS + 4 {
        std::fs::write(layouts.join(format!("l{n:04}.toml")), FILE).unwrap();
    }
    let listed = list_user_layouts(&config, &home).unwrap();
    assert_eq!(listed.len(), layout::MAX_LISTED_LAYOUTS);
    assert_eq!(listed[0].name, "l0000");
    assert_eq!(listed[255].name, "l0255");
    assert!(listed.iter().all(|l| l.summary.is_ok()));

    // A layouts folder that is a file is an error, not an empty list.
    let odd = dir.join("odd");
    std::fs::create_dir_all(&odd).unwrap();
    std::fs::write(odd.join("layouts"), "x").unwrap();
    assert!(list_user_layouts(&odd, &home).is_err());
}

#[test]
fn a_layout_file_is_read_whole_or_not_at_all() {
    let dir = TempDir::new("layouts-read");
    let file = dir.join("dev.toml");
    assert_eq!(
        read_layout_file(&file).unwrap_err().message,
        "cannot open the file: entity not found"
    );
    std::fs::write(&file, FILE).unwrap();
    assert_eq!(read_layout_file(&file).unwrap(), FILE);
    // A link to a file is followed: a project may link its layout.
    let link = dir.join("link.toml");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert_eq!(read_layout_file(&link).unwrap(), FILE);
    // A folder is not a file.
    assert_eq!(
        read_layout_file(dir.path()).unwrap_err().message,
        "this is not a regular file"
    );
    // Neither is a pipe or a device, also behind a link. With nobody
    // writing to the pipe, an open that waited would hang this test.
    let pipe = dir.join("pipe.toml");
    // `mkfifo(1)`: rustix has `mknodat` on Linux only, and the test runs
    // on macOS too.
    assert!(
        std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let pipe_link = dir.join("pipe-link.toml");
    std::os::unix::fs::symlink(&pipe, &pipe_link).unwrap();
    let device_link = dir.join("device-link.toml");
    std::os::unix::fs::symlink("/dev/null", &device_link).unwrap();
    for odd in [
        pipe.as_path(),
        &pipe_link,
        Path::new("/dev/null"),
        &device_link,
    ] {
        assert_eq!(
            read_layout_file(odd).unwrap_err().message,
            "this is not a regular file",
            "{}",
            odd.display()
        );
    }
    // A link to nothing.
    let dangling = dir.join("dangling.toml");
    std::os::unix::fs::symlink(dir.join("nowhere"), &dangling).unwrap();
    assert_eq!(
        read_layout_file(&dangling).unwrap_err().message,
        "cannot open the file: entity not found"
    );
    // One byte past the limit is still handed over, so the parser can
    // say that the file is too large; no more than that is read.
    let big = dir.join("big.toml");
    std::fs::write(&big, vec![b'#'; layout::MAX_FILE_BYTES + 100]).unwrap();
    let bytes = read_layout_file(&big).unwrap();
    assert_eq!(bytes.len(), layout::MAX_FILE_BYTES + 1);
    let source = LayoutSource {
        kind: LayoutKind::Project,
        file: &big,
        folder: dir.path(),
        home: dir.path(),
    };
    let errors = parse_layout(&bytes, &source).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].message, "the file is larger than 256 KiB");
}
