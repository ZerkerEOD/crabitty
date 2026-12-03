//! `sync.json` (spec 11.2) under the file discipline of 4.2: atomic, 0600,
//! a planted, linked, foreign-mode or damaged file refused and left as it
//! is.

use std::path::PathBuf;

use crabitty_sync::{SyncError, SyncKey, SyncState};

fn tmp(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sync-state-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn sample() -> SyncState {
    let k = SyncKey::new([3; 32], 4, [5; 16]);
    let mut s = SyncState::for_key(&k);
    let r = s.record_mut(&k, "config").unwrap();
    r.version = 9;
    r.applied = Some([1; 32]);
    s.record_mut(&k, "plugin:io.example.ssh/hosts.toml")
        .unwrap()
        .version = 2;
    s
}

#[cfg(unix)]
fn refused(r: Result<impl std::fmt::Debug, SyncError>) -> bool {
    matches!(r, Err(SyncError::Refused(_)))
}

#[test]
fn round_trip_atomic_and_private() {
    let d = tmp("rt");
    let p = d.join("device").join("sync.json");
    assert!(SyncState::load_opt(&p).unwrap().is_none());
    assert!(SyncState::load(&p).is_err());
    let s = sample();
    s.save(&p).unwrap();
    assert_eq!(SyncState::load(&p).unwrap(), s);
    // Saving again replaces it; no temporary file is left behind.
    let mut s2 = s.clone();
    s2.epoch = 5;
    s2.save(&p).unwrap();
    assert_eq!(SyncState::load(&p).unwrap(), s2);
    let names: Vec<_> = std::fs::read_dir(p.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("sync.json")]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |q: &std::path::Path| std::fs::metadata(q).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&p), 0o600);
        assert_eq!(mode(p.parent().unwrap()), 0o700);
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn damaged_files_are_refused_and_kept() {
    let d = tmp("damaged");
    let p = d.join("sync.json");
    sample().save(&p).unwrap();
    for bad in [
        &b"{"[..],
        b"",
        b"null",
        b"{\"v\":1}",
        b"{\"v\":1,\"ns\":\"00000000000000000000000000000000\",\"epoch\":1,\"blobs\":[]}",
    ] {
        std::fs::write(&p, bad).unwrap();
        assert!(matches!(SyncState::load(&p), Err(SyncError::Invalid(_))));
        assert_eq!(std::fs::read(&p).unwrap(), bad, "never repaired");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[cfg(unix)]
#[test]
fn planted_and_linked_files_are_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tmp("planted");
    let p = d.join("sync.json");
    sample().save(&p).unwrap();
    let good = std::fs::read(&p).unwrap();

    // Too open.
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(refused(SyncState::load(&p)));
    assert!(refused(sample().save(&p)));
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();

    // A second hard link.
    let other = d.join("other");
    std::fs::hard_link(&p, &other).unwrap();
    assert!(refused(SyncState::load(&p)));
    std::fs::remove_file(&other).unwrap();
    assert!(SyncState::load(&p).is_ok());

    // A symbolic link in its place (to a valid file): refused, and saving
    // does not write through it.
    let real = d.join("real.json");
    std::fs::rename(&p, &real).unwrap();
    std::os::unix::fs::symlink(&real, &p).unwrap();
    assert!(refused(SyncState::load(&p)));
    assert!(refused(sample().save(&p)));
    assert_eq!(std::fs::read(&real).unwrap(), good);
    std::fs::remove_file(&p).unwrap();

    // A directory or a FIFO in its place.
    std::fs::create_dir(&p).unwrap();
    assert!(SyncState::load(&p).is_err());
    assert!(sample().save(&p).is_err());
    std::fs::remove_dir(&p).unwrap();
    // `mkfifo(1)`: rustix has `mknodat` on Linux only, and the test runs
    // on macOS too.
    assert!(
        std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&p)
            .status()
            .unwrap()
            .success()
    );
    assert!(refused(SyncState::load(&p)), "a FIFO never blocks the load");
    std::fs::remove_file(&p).unwrap();

    // Oversized.
    std::fs::write(&p, vec![b' '; 300 << 10]).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(refused(SyncState::load(&p)));
    std::fs::remove_file(&p).unwrap();

    // A directory writable by others, or a linked directory.
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(refused(SyncState::load(&p)));
    assert!(refused(sample().save(&p)));
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    let linked = tmp("planted-link");
    std::os::unix::fs::symlink(&d, &linked).unwrap();
    assert!(refused(SyncState::load(&linked.join("real.json"))));
    let _ = std::fs::remove_file(&linked);
    let _ = std::fs::remove_dir_all(&d);
}
