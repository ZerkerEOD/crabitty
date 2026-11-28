//! The data folder is private (Unix): new folders are 0700 and new files
//! 0600, and folders and files that exist with wider rights are tightened
//! when the log opens.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::*;
use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::log::AuditLog;
use crabitty_plugin_audit_log::record;
use crabitty_plugin_audit_log::service::Service;
use crabitty_plugin_audit_log::store::DirStore;

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

fn set(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

/// Every folder and file under `dir` with its mode.
fn tree(dir: &Path) -> Vec<(std::path::PathBuf, u32)> {
    let mut out = vec![(dir.to_path_buf(), mode(dir))];
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(tree(&p));
        } else {
            out.push((p.clone(), mode(&p)));
        }
    }
    out
}

fn all_private(dir: &Path) {
    for (p, m) in tree(dir) {
        let want = if p.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(m, want, "{} is {m:o}", p.display());
    }
}

#[test]
fn new_folders_and_files_are_private() {
    let dir = temp_dir("perm-new");
    let mut host = FakeHost::default();
    let mut a = Service::new(&dir);
    a.handle(&mut host, "guest.activate", &activation());
    // A second instance makes its own chain folder and lock.
    let mut b = Service::new(&dir);
    b.handle(&mut host, "guest.activate", &activation());
    assert!(b.chain().starts_with("log2@"));
    b.handle(&mut host, "guest.deactivate", &[]);
    a.handle(&mut host, "guest.deactivate", &[]);
    for p in ["LOCK", "log2", "recordings"] {
        assert!(dir.join(p).exists(), "{p}");
    }
    assert!(dir.join(b.chain()).join("LOCK").is_file());
    all_private(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn existing_folders_and_files_are_tightened() {
    let dir = temp_dir("perm-old");
    // A log and a recording as an earlier version left them: readable by
    // every account.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let clock = ManualClock::new(now - 60_000);
    let (mut log, _) = AuditLog::open(
        Box::new(DirStore::new(dir.join("log")).unwrap()),
        Box::new(clock),
        cfg_v(record::V1),
        Some(signer()),
    )
    .unwrap();
    log.append(&cmd_body(1, record::V1)).unwrap();
    log.close().unwrap();
    drop(log);
    std::fs::create_dir_all(dir.join("recordings")).unwrap();
    std::fs::write(dir.join("recordings").join("pane-1.cast"), b"{}\n").unwrap();
    std::fs::write(dir.join("LOCK"), b"pid 1").unwrap();
    for (p, _) in tree(&dir) {
        set(&p, if p.is_dir() { 0o755 } else { 0o644 });
    }
    assert_eq!(mode(&dir), 0o755);
    let mut host = FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    all_private(&dir);
    svc.handle(&mut host, "guest.deactivate", &[]);
    all_private(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}
