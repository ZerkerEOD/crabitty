//! Opening pushes (mobile spec 8.3, 8.4, 20.1): sealed events under the
//! current and previous epoch, the attempt bound, duplicates and stale
//! events, notices, Web Push bodies.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_relay_client::encoding::{b64_encode, hex_encode};
use crabitty_relay_client::push::{PushPayload, k_push, seal_push};
use crabitty_relay_client::{Notice, NoticeHost, NoticeKind, NotifyKey, seal_notice};

use super::fuzz::MemoryStore;
use super::state::{HostEntry, PushFile, RelayEntry};
use super::*;

const NOW: u64 = 1_800_000_000_000;
const ID: &str = "01KAB3CDEFGHJKMNPQRSTVWXYZ";

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mpush-open-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn host_id(i: usize) -> String {
    format!("{i:032x}")
}

fn host(i: usize, epoch: u32) -> HostEntry {
    HostEntry {
        id: host_id(i),
        name: format!("host {i}"),
        epoch,
        push: true,
        relay: None,
        watch: Some(hex_encode(&[i as u8; 16])),
        failure: None,
    }
}

fn relay(n: u8) -> RelayEntry {
    RelayEntry {
        url: format!("https://relay{n}.example"),
        push_id: hex_encode(&[n; 16]),
        provider: "fake".into(),
        token_sha256: "0".repeat(64),
        told: vec![],
        vapid: None,
        inbox_after: 0,
    }
}

fn key(i: usize, epoch: u32) -> [u8; 32] {
    let mut k = [0u8; 32];
    k[0] = i as u8;
    k[1] = epoch as u8;
    k[2] = 0xAA;
    k
}

/// A state dir with `hosts` hosts at epoch 5 (keys for epochs 3 to 5 in
/// the store) and `relays` registrations.
fn setup(tag: &str, hosts: usize, relays: u8) -> (PathBuf, Arc<MemoryStore>) {
    let d = temp(tag);
    let f = PushFile {
        relays: (1..=relays).map(relay).collect(),
        hosts: (0..hosts).map(|i| host(i, 5)).collect(),
        ..PushFile::default()
    };
    f.save(&d).unwrap();
    let store = Arc::new(MemoryStore::default());
    for i in 0..hosts {
        for e in 3..=5 {
            store.put(
                &relay_service(),
                &k_notify_name(&host_id(i), e),
                &hex_encode(&key(i, e)),
            );
        }
    }
    (d, store)
}

fn payload(id: &str, at: u64) -> PushPayload {
    PushPayload::new(id, "command.finished", "build", "make finished", at).unwrap()
}

fn sealed(i: usize, epoch: u32, push_id: u8, p: &PushPayload) -> Vec<u8> {
    seal_push(&k_push(&key(i, epoch)), &[push_id; 16], p).unwrap()
}

fn open(d: &Path, s: &Arc<MemoryStore>, p: &[u8], now: u64) -> PushOpen {
    super::open_push(
        d.to_string_lossy().into_owned(),
        Arc::clone(s) as Arc<dyn PushKeyStore>,
        p.to_vec(),
        now,
    )
}

#[test]
fn a_sealed_event_opens_under_the_current_and_previous_epoch_only() {
    let (d, s) = setup("epochs", 3, 1);
    let c = match open(&d, &s, &sealed(1, 5, 1, &payload(ID, NOW)), NOW) {
        PushOpen::Notification { content } => content,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        c,
        NotificationContent {
            host: host_id(1),
            host_name: "host 1".into(),
            kind: "command.finished".into(),
            headline: "Command finished".into(),
            session: Some("build".into()),
            title: "make finished".into(),
            at_ms: NOW,
            event_id: ID.into(),
            collapse: None,
        }
    );
    let p = payload("01KAB3CDEFGHJKMNPQRSTVWXY0", NOW);
    assert!(matches!(
        open(&d, &s, &sealed(2, 4, 1, &p), NOW),
        PushOpen::Notification { content } if content.host == host_id(2)
    ));
    // Two epochs back: not tried.
    let p = payload("01KAB3CDEFGHJKMNPQRSTVWXY1", NOW);
    assert_eq!(
        open(&d, &s, &sealed(2, 3, 1, &p), NOW),
        PushOpen::Unreadable
    );
    // Another push_id, an unknown key.
    assert_eq!(
        open(&d, &s, &sealed(0, 5, 9, &p), NOW),
        PushOpen::Unreadable
    );
    assert_eq!(
        open(&d, &s, &sealed(7, 5, 1, &p), NOW),
        PushOpen::Unreadable
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn duplicates_and_stale_events_are_dropped() {
    let (d, s) = setup("dup", 1, 1);
    let blob = sealed(0, 5, 1, &payload(ID, NOW));
    assert!(matches!(
        open(&d, &s, &blob, NOW),
        PushOpen::Notification { .. }
    ));
    assert_eq!(open(&d, &s, &blob, NOW + 5), PushOpen::Duplicate);
    // The same event resealed (another relay, another nonce): still one.
    assert_eq!(
        open(&d, &s, &sealed(0, 5, 1, &payload(ID, NOW)), NOW),
        PushOpen::Duplicate
    );
    let day = 24 * 3600 * 1000;
    let old = payload("01KAB3CDEFGHJKMNPQRSTVWXY2", NOW - day - 1);
    assert_eq!(open(&d, &s, &sealed(0, 5, 1, &old), NOW), PushOpen::Stale);
    let ahead = payload("01KAB3CDEFGHJKMNPQRSTVWXY3", NOW + 11 * 60 * 1000);
    assert_eq!(open(&d, &s, &sealed(0, 5, 1, &ahead), NOW), PushOpen::Stale);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn at_most_128_attempts_per_payload() {
    // 64 hosts × 2 epochs = 128 keys: the first push_id uses the whole
    // budget, so a payload for the second registration is never tried.
    let (d, s) = setup("bound", 64, 2);
    let p = payload(ID, NOW);
    assert!(matches!(
        open(&d, &s, &sealed(63, 4, 1, &p), NOW),
        PushOpen::Notification { content } if content.host == host_id(63)
    ));
    let p = payload("01KAB3CDEFGHJKMNPQRSTVWXY4", NOW);
    assert_eq!(
        open(&d, &s, &sealed(0, 5, 2, &p), NOW),
        PushOpen::Unreadable
    );
    // With fewer hosts the second registration is reached.
    let (d2, s2) = setup("bound2", 2, 2);
    assert!(matches!(
        open(&d2, &s2, &sealed(1, 5, 2, &p), NOW),
        PushOpen::Notification { .. }
    ));
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&d2);
}

#[test]
fn unusable_state_or_input_is_unreadable() {
    let (d, s) = setup("bad", 1, 1);
    let blob = sealed(0, 5, 1, &payload(ID, NOW));
    for junk in [&b""[..], b"\x01", b"{}", b"[1,2]", &[1u8; 700][..]] {
        assert_eq!(open(&d, &s, junk, NOW), PushOpen::Unreadable);
    }
    // A damaged push.json: refused, never repaired.
    let p = state_path(&d, state::PUSH_FILE);
    std::fs::write(&p, b"{\"v\":1}").unwrap();
    assert_eq!(open(&d, &s, &blob, NOW), PushOpen::Unreadable);
    assert_eq!(std::fs::read(&p).unwrap(), b"{\"v\":1}");
    // No state at all.
    assert_eq!(open(&temp("none"), &s, &blob, NOW), PushOpen::Unreadable);
    // A key-store value that is not hex is no key.
    let (d2, s2) = setup("badkey", 1, 1);
    s2.put(&relay_service(), &k_notify_name(&host_id(0), 5), "zz");
    s2.put(&relay_service(), &k_notify_name(&host_id(0), 4), "");
    assert_eq!(open(&d2, &s2, &blob, NOW), PushOpen::Unreadable);
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&d2);
}

fn notice_json(i: usize, epoch: u32, handle: [u8; 16], kind: NoticeKind) -> Vec<u8> {
    let n = Notice {
        kind,
        host: NoticeHost {
            id: "0123456789abcdef".into(),
            label: "lab\u{7}box".into(),
            tags: vec![],
        },
        prepared_at: 1,
    };
    let sealed = seal_notice(&NotifyKey::from_bytes(key(i, epoch)), &handle, &n).unwrap();
    format!(
        r#"{{"v":1,"notice":"{}","handle":"{}"}}"#,
        b64_encode(&sealed),
        hex_encode(&handle)
    )
    .into_bytes()
}

#[test]
fn notices_open_under_the_watch_key() {
    let (d, s) = setup("notice", 3, 1);
    let n = notice_json(2, 5, [2; 16], NoticeKind::Unreachable);
    let c = match open(&d, &s, &n, NOW) {
        PushOpen::Notification { content } => content,
        other => panic!("{other:?}"),
    };
    assert_eq!(c.host, host_id(2));
    assert_eq!(c.kind, "host.unreachable");
    assert_eq!(c.headline, "Host unreachable");
    assert_eq!(c.title, "labbox", "sanitised");
    assert_eq!(c.at_ms, NOW);
    assert!(c.event_id.starts_with("n-"));
    assert_eq!(open(&d, &s, &n, NOW + 1), PushOpen::Duplicate);
    // The same notice for a second outage hours later is shown again.
    let later = NOW + 2 * 60 * 60 * 1000;
    assert!(matches!(
        open(&d, &s, &n, later),
        PushOpen::Notification { .. }
    ));
    assert_eq!(open(&d, &s, &n, later + 1), PushOpen::Duplicate);
    // The previous epoch also opens; a handle the index does not know is
    // tried against every host.
    let n = notice_json(1, 4, [9; 16], NoticeKind::Recovered);
    assert!(matches!(
        open(&d, &s, &n, NOW),
        PushOpen::Notification { content } if content.host == host_id(1) && content.kind == "host.recovered"
    ));
    // Sealed for another handle than it claims.
    let mut bad = notice_json(0, 5, [0; 16], NoticeKind::Unreachable);
    let s_bad = String::from_utf8(bad.clone())
        .unwrap()
        .replace(&hex_encode(&[0; 16]), &hex_encode(&[1; 16]));
    bad = s_bad.into_bytes();
    assert_eq!(open(&d, &s, &bad, NOW), PushOpen::Unreadable);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn web_push_bodies_open_with_the_stored_keys() {
    let (d, s) = setup("webpush", 1, 1);
    let ua = webpush::new_secret().unwrap();
    s.put(&push_service(), WEBPUSH_PRIVATE, &hex_encode(&*ua.private));
    s.put(&push_service(), WEBPUSH_AUTH, &hex_encode(&*ua.auth));
    let blob = sealed(0, 5, 1, &payload(ID, NOW));
    let h = b64_encode(&blob);
    let body =
        webpush::encrypt_with(&[9; 32], &[1; 16], &ua.public, &ua.auth, h.as_bytes()).unwrap();
    let st: Arc<dyn PushKeyStore> = s.clone();
    let dir = d.to_string_lossy().into_owned();
    assert!(matches!(
        super::open_webpush(dir.clone(), Arc::clone(&st), body.clone(), NOW),
        PushOpen::Notification { .. }
    ));
    assert_eq!(
        super::open_webpush(dir.clone(), Arc::clone(&st), body, NOW),
        PushOpen::Duplicate
    );
    // The record's plaintext must be the base64url field.
    let raw = webpush::encrypt_with(&[9; 32], &[1; 16], &ua.public, &ua.auth, &blob).unwrap();
    assert_eq!(
        super::open_webpush(dir.clone(), Arc::clone(&st), raw, NOW),
        PushOpen::Unreadable
    );
    // Without keys nothing opens.
    let empty: Arc<dyn PushKeyStore> = Arc::new(MemoryStore::default());
    let body =
        webpush::encrypt_with(&[9; 32], &[1; 16], &ua.public, &ua.auth, h.as_bytes()).unwrap();
    assert_eq!(
        super::open_webpush(dir, empty, body, NOW),
        PushOpen::Unreadable
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_field_decoder_is_strict() {
    assert_eq!(decode_field("AQID".into()), Some(vec![1, 2, 3]));
    for bad in ["", "AQID=", "AQ+D", "AQ D", "A", &"A".repeat(MAX_FIELD + 4)] {
        assert_eq!(decode_field(bad.to_owned()), None, "{bad}");
    }
}

#[test]
fn headlines_cover_the_rule_snippet_kinds() {
    for k in [
        "command.finished",
        "session.exited",
        "plugin:agents/permission",
        "plugin:agents/waiting",
    ] {
        assert_ne!(headline(k), headline("something.else"), "{k}");
    }
}

#[test]
fn fuzz_seeds_open_as_intended() {
    let seeds = fuzz::seeds();
    assert!(seeds.len() >= 8);
    for (target, _, data) in &seeds {
        match *target {
            "push_open" => fuzz::push_open(data),
            _ => fuzz::webpush_body(data),
        }
    }
}
