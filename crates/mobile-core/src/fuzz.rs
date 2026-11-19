//! Fuzz target bodies (mobile spec 20.1: `pair_input`,
//! `mobile_state_files`), shared by the cargo-fuzz binaries in `fuzz/` and
//! the crate's stable replay test over `fuzz/seeds/` and
//! `fuzz/regressions/`. Each body must never panic on any input; the
//! `assert!`s are the properties a finding breaks. Behind `testing`: no
//! product build links it.
//!
//! The parsers of `hosts.json`, `settings.json`, `last-view.json` and
//! `theme-sync.json` live in private modules of `hosts` and `sync`; this
//! module compiles those very source files a second time (`#[path]`), so
//! the fuzzer runs the shipped code without the modules being widened.
//! `push.json` and `push-seen.json` belong to the push crate and are
//! reached through its public interface.

#![allow(dead_code, unreachable_pub, clippy::duplicate_mod)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use crabitty_grant::{Service, ServiceUrl};
use crabitty_mobile_push::open::seen::{self, Seen};
use crabitty_mobile_push::open::state::{PushFile, StateError};
use crabitty_pairing::{JoinUri, PairUri, short_code_decode, short_code_encode};

use crate::api::{PairInputKind, PairPreview};

// `hosts/model.rs` names `super::files::FILE_CAP`: the hosts module's own
// file discipline, compiled here as `files`. Loading these files a second
// time is the point (the shipped parsers, unwidened).
#[allow(clippy::duplicate_mod)]
#[path = "hosts/files.rs"]
mod files;
#[allow(clippy::duplicate_mod)]
#[path = "hosts/model.rs"]
mod hosts_model;
#[allow(clippy::duplicate_mod)]
#[path = "sync/files.rs"]
mod sync_files;

use hosts_model::{HostsFile, LastViewFile, SettingsFile};
use sync_files::ModuleState;

/// The `render` refusal of the hosts module's files: a body that parsed
/// may re-serialise (pretty) beyond the cap; anything else is a finding.
const HOSTS_TOO_LARGE: &str = "larger than 64 KiB";

/// The clock the push-seen checks run at.
pub const FUZZ_NOW_MS: u64 = 1_800_000_000_000;

/// The id the push-seen body records.
const FUZZ_SEEN_ID: &str = "fuzz-event-id";

// ------------------------------------------------------------- pair_input

/// `pair_input`: everything a scan, a paste or a typed field feeds into
/// pairing on the phone. The input as text (lossy UTF-8: the apps hand
/// over strings) and with `<PAIR_URI_SCHEME>:` in front (seeds and
/// mutations carry no product name): `parse_pair_input` (the pairing and
/// sync-join URIs), `fingerprint_of`, the short code of `pair_check` and
/// `pair_confirmed`, and a relay or sync URL as the settings store it.
pub fn pair_input(data: &[u8]) {
    let s = String::from_utf8_lossy(data);
    pair_once(&s);
    pair_once(&format!("{}:{s}", crabitty_brand::PAIR_URI_SCHEME));
}

fn pair_once(text: &str) {
    let p = crate::api::parse_pair_input(text.to_owned());
    check_preview(text.trim(), &p);
    let _ = crate::api::fingerprint_of(text.to_owned());
    if let Ok((prefix, secret)) = short_code_decode(text.trim()) {
        let again = short_code_encode(prefix, &secret);
        assert_eq!(short_code_decode(&again).ok(), Some((prefix, secret)));
    }
    for kind in [Service::Relay, Service::Sync] {
        if let Ok(u) = ServiceUrl::parse(text.trim(), kind) {
            stored_service_url(&u, kind);
        }
    }
}

/// The preview says exactly what the strict parsers found.
fn check_preview(t: &str, p: &PairPreview) {
    if let Ok(u) = PairUri::parse(t) {
        assert_eq!(p.kind, PairInputKind::Invitation);
        assert_eq!(p.daemon_name.as_deref(), Some(u.daemon_name.as_str()));
        assert_eq!(p.direct, u.endpoints);
        assert_eq!(p.expires_ms, Some(u.expires_ms));
        assert_eq!(p.hosted, u.broker.is_some());
        assert_eq!(p.joins_sync, u.join.is_some());
        assert!(p.role.is_some());
        let shown = crate::api::fingerprint_of(u.daemon_key_id.hex()).ok();
        assert_eq!(
            p.fingerprint, shown,
            "the sheet shows the key's fingerprint"
        );
        return;
    }
    assert!(p.daemon_name.is_none() && p.fingerprint.is_none() && p.role.is_none());
    assert!(p.direct.is_empty() && !p.hosted && !p.joins_sync);
    if let Ok(j) = JoinUri::parse(t) {
        assert_eq!(p.kind, PairInputKind::SyncJoin);
        assert_eq!(p.expires_ms, Some(j.expires_ms));
    } else {
        assert_eq!(p.kind, PairInputKind::Unknown);
        assert_eq!(p.expires_ms, None);
    }
}

/// A URL the user typed is stored as `set_service_url` stores it: its
/// base in `settings.json` (the credential goes to the key store), which
/// the file's checks accept and which reads back unchanged.
fn stored_service_url(u: &ServiceUrl, kind: Service) {
    let mut s = SettingsFile::default();
    let has_cred = u.credential().is_some();
    match kind {
        Service::Relay => {
            s.relay_url = Some(u.base());
            s.relay_credential = has_cred;
        }
        _ => {
            s.sync_url = Some(u.base());
            s.sync_credential = has_cred;
        }
    }
    let b = s
        .to_json()
        .expect("a stored service URL passes the settings checks");
    assert_eq!(SettingsFile::from_json(&b).ok(), Some(s));
}

// ----------------------------------------------------- mobile_state_files

/// The state files whose parser accepted `data`, by file name.
#[must_use]
pub fn state_files_accepting(data: &[u8]) -> Vec<&'static str> {
    let mut out = Vec::new();
    if hosts_json(data) {
        out.push("hosts.json");
    }
    if settings_json(data) {
        out.push("settings.json");
    }
    if last_view_json(data) {
        out.push("last-view.json");
    }
    if push_json(data) {
        out.push("push.json");
    }
    if push_seen_json(data) {
        out.push("push-seen.json");
    }
    if theme_sync_json(data) {
        out.push("theme-sync.json");
    }
    out
}

/// `mobile_state_files`: the input as each of the phone's state files.
/// A parse never panics; a file that parses re-serialises (unless only
/// the size cap refuses the re-serialised form) and parses back to the
/// same value; a refused `push-seen.json` is left as it was.
pub fn mobile_state_files(data: &[u8]) {
    let _ = state_files_accepting(data);
}

fn hosts_json(data: &[u8]) -> bool {
    let Ok(f) = HostsFile::from_json(data) else {
        return false;
    };
    match f.to_json() {
        Ok(b) => assert_eq!(HostsFile::from_json(&b).ok(), Some(f)),
        Err(e) => assert_eq!(e, HOSTS_TOO_LARGE),
    }
    true
}

fn settings_json(data: &[u8]) -> bool {
    let Ok(s) = SettingsFile::from_json(data) else {
        return false;
    };
    match s.to_json() {
        Ok(b) => assert_eq!(SettingsFile::from_json(&b).ok(), Some(s)),
        Err(e) => assert_eq!(e, HOSTS_TOO_LARGE),
    }
    true
}

fn last_view_json(data: &[u8]) -> bool {
    let Ok(v) = LastViewFile::from_json(data) else {
        return false;
    };
    match v.to_json() {
        Ok(b) => assert_eq!(LastViewFile::from_json(&b).ok(), Some(v)),
        Err(e) => assert_eq!(e, HOSTS_TOO_LARGE),
    }
    true
}

fn push_json(data: &[u8]) -> bool {
    let Ok(f) = PushFile::from_json(data) else {
        return false;
    };
    match f.to_json() {
        Ok(b) => assert_eq!(PushFile::from_json(&b).ok(), Some(f)),
        Err(e) => assert!(
            matches!(e, StateError::Damaged("over 64 KiB")),
            "a parsed push.json does not re-serialise: {e}"
        ),
    }
    true
}

/// A private state directory per process and thread (the files'
/// discipline wants a directory of ours, mode 0700; the replay test runs
/// bodies on several threads at once).
fn state_dir() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static D: PathBuf = {
            let d = std::env::temp_dir().join(format!(
                "mcore-fuzz-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = crabitty_mobile_push::open::create_dir(&d);
            let _ = crabitty_mobile_push::open::create_dir(
                &d.join(crabitty_mobile_push::open::MOBILE_DIR),
            );
            d
        };
    }
    D.with(Clone::clone)
}

/// `push-seen.json` through the push crate's reader and writer: the
/// input is the file; a lookup never panics; recording an id either
/// refuses the file (and leaves it as it was) or records it, after which
/// the id is seen and a second record is a duplicate.
fn push_seen_json(data: &[u8]) -> bool {
    let d = state_dir();
    let dir = d.as_path();
    let p = crabitty_mobile_push::open::state_path(dir, seen::SEEN_FILE);
    if crabitty_mobile_push::open::write_atomic(&p, data).is_err() {
        return false;
    }
    let _ = seen::was_seen(dir, FUZZ_SEEN_ID, FUZZ_NOW_MS);
    // Dated as late as possible, so the cap's "oldest first" never drops
    // the id just recorded (the file may hold entries dated ahead).
    match seen::check_and_record(dir, FUZZ_SEEN_ID, u64::MAX, FUZZ_NOW_MS) {
        Seen::Unavailable => {
            let now = std::fs::read(&p).ok();
            assert_eq!(
                now.as_deref(),
                Some(data),
                "a refused file is never repaired"
            );
            false
        }
        Seen::New | Seen::Duplicate => {
            // The file parsed: a lookup and a second record agree.
            assert!(seen::was_seen(dir, FUZZ_SEEN_ID, FUZZ_NOW_MS));
            assert_eq!(
                seen::check_and_record(dir, FUZZ_SEEN_ID, u64::MAX, FUZZ_NOW_MS),
                Seen::Duplicate
            );
            true
        }
    }
}

/// `theme-sync.json` through the sync module's own load and save.
fn theme_sync_json(data: &[u8]) -> bool {
    let dir = state_dir();
    let p = dir.join("theme-sync.json");
    if std::fs::write(&p, data).is_err() {
        return false;
    }
    let Ok(Some(s)) = ModuleState::load(&p) else {
        return false;
    };
    let q = dir.join("theme-sync-again.json");
    match s.save(&q) {
        Ok(()) => assert_eq!(ModuleState::load(&q).ok(), Some(Some(s))),
        Err(e) => assert!(
            e.contains("too large"),
            "a loaded theme-sync.json does not save: {e}"
        ),
    }
    true
}
