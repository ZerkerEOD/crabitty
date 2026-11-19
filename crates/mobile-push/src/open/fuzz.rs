//! Fuzz target bodies (mobile spec 20.1: `push_open`, `webpush_body`),
//! shared by the cargo-fuzz binaries in `fuzz/` and the crate's stable
//! replay test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must
//! never panic on any input.
//!
//! The bodies open against a fixed state directory (one indexed host
//! whose `K_notify` is [`FUZZ_K_NOTIFY`], one relay registration with
//! [`FUZZ_PUSH_ID`], a watch [`FUZZ_HANDLE`]) and fixed Web Push keys, so
//! seeds can carry payloads, notices and bodies that open.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crabitty_relay_client::encoding::{b64_encode, hex_encode};
use crabitty_relay_client::push::{PushPayload, k_push, seal_push_with_nonce};
use crabitty_relay_client::{Notice, NoticeHost, NoticeKind, NotifyKey};

use super::state::{Current, HostEntry, PushFile, RelayEntry};
use super::{WEBPUSH_AUTH, WEBPUSH_PRIVATE, push_service, relay_service, webpush};
use crate::PushKeyStore;

/// The indexed host's key id.
pub const FUZZ_HOST: &str = "0123456789abcdef0123456789abcdef";
/// Its `K_notify` (current epoch 1).
pub const FUZZ_K_NOTIFY: [u8; 32] = [0x42; 32];
/// The registration's `push_id`.
pub const FUZZ_PUSH_ID: [u8; 16] = [0x02; 16];
/// The host's watch handle.
pub const FUZZ_HANDLE: [u8; 16] = [0x01; 16];
/// The clock of the bodies (payload seeds are dated close to it).
pub const FUZZ_NOW_MS: u64 = 1_800_000_000_000;
/// The Web Push private scalar (a test key).
pub const FUZZ_UA_PRIVATE: [u8; 32] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32,
];
/// The Web Push auth secret (a test value).
pub const FUZZ_AUTH: [u8; 16] = [0x11; 16];

/// A key store in memory.
#[derive(Default)]
pub struct MemoryStore(pub Mutex<BTreeMap<(String, String), String>>);

impl MemoryStore {
    /// Stores a value.
    pub fn put(&self, service: &str, name: &str, value: &str) {
        if let Ok(mut m) = self.0.lock() {
            m.insert((service.to_owned(), name.to_owned()), value.to_owned());
        }
    }
}

impl PushKeyStore for MemoryStore {
    fn get(&self, service: String, name: String) -> Option<String> {
        self.0.lock().ok()?.get(&(service, name)).cloned()
    }
}

struct Fixture {
    dir: PathBuf,
    store: MemoryStore,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("mpush-fuzz-{}", std::process::id()));
        let file = PushFile {
            v: 1,
            seq: 0,
            current: Some(Current {
                provider: "fake".into(),
                token_sha256: "0".repeat(64),
            }),
            relays: vec![RelayEntry {
                url: "https://relay.example".into(),
                push_id: hex_encode(&FUZZ_PUSH_ID),
                provider: "fake".into(),
                token_sha256: "0".repeat(64),
                told: vec![FUZZ_HOST.into()],
                vapid: None,
                inbox_after: 0,
            }],
            hosts: vec![HostEntry {
                id: FUZZ_HOST.into(),
                name: "fuzz host".into(),
                epoch: 1,
                push: true,
                relay: Some("https://relay.example".into()),
                watch: Some(hex_encode(&FUZZ_HANDLE)),
                failure: None,
            }],
        };
        let _ = file.save(&dir);
        let store = MemoryStore::default();
        store.put(
            &relay_service(),
            &super::k_notify_name(FUZZ_HOST, 1),
            &hex_encode(&FUZZ_K_NOTIFY),
        );
        store.put(
            &push_service(),
            WEBPUSH_PRIVATE,
            &hex_encode(&FUZZ_UA_PRIVATE),
        );
        store.put(&push_service(), WEBPUSH_AUTH, &hex_encode(&FUZZ_AUTH));
        Fixture { dir, store }
    })
}

/// `push_open`: a delivered payload `P` (sealed event or notice JSON) and
/// the same bytes as a provider field `h`.
pub fn push_open(data: &[u8]) {
    let f = fixture();
    let _ = super::open_push_at(&f.dir, &f.store, data, FUZZ_NOW_MS);
    if let Ok(s) = std::str::from_utf8(data)
        && let Some(p) = super::decode_field(s.to_owned())
    {
        let _ = super::open_push_at(&f.dir, &f.store, &p, FUZZ_NOW_MS);
    }
}

/// `webpush_body`: an RFC 8291 body for the fixed keys, then the inner
/// payload as `push_open` opens it.
pub fn webpush_body(data: &[u8]) {
    let f = fixture();
    let _ = webpush::decrypt(&FUZZ_UA_PRIVATE, &FUZZ_AUTH, data);
    if let Some(p) = super::webpush_payload(&f.store, data) {
        let _ = super::open_push_at(&f.dir, &f.store, &p, FUZZ_NOW_MS);
    }
}

/// Seeds for both targets, `(target, name, bytes)`: payloads and notices
/// that open, ones that must not, and Web Push bodies around them.
#[must_use]
pub fn seeds() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let mut out = Vec::new();
    let k = k_push(&FUZZ_K_NOTIFY);
    let p = PushPayload::new(
        "01KAB3CDEFGHJKMNPQRSTVWXYZ",
        "command.finished",
        "build",
        "make finished",
        FUZZ_NOW_MS - 1000,
    );
    let Ok(p) = p else { return out };
    let Ok(sealed) = seal_push_with_nonce(&k, &[3; 12], &FUZZ_PUSH_ID, &p) else {
        return out;
    };
    out.push(("push_open", "sealed_ok", sealed.clone()));
    out.push((
        "push_open",
        "sealed_field",
        b64_encode(&sealed).into_bytes(),
    ));
    let mut bad = sealed.clone();
    if let Some(b) = bad.last_mut() {
        *b ^= 1;
    }
    out.push(("push_open", "sealed_tampered", bad));
    out.push(("push_open", "sealed_short", sealed[..20].to_vec()));
    let notice = Notice {
        kind: NoticeKind::Unreachable,
        host: NoticeHost {
            id: "0123456789abcdef".into(),
            label: "fuzz host".into(),
            tags: vec![],
        },
        prepared_at: FUZZ_NOW_MS,
    };
    if let Ok(n) = crabitty_relay_client::notice::seal_notice_with_nonce(
        &NotifyKey::from_bytes(FUZZ_K_NOTIFY),
        &[4; 12],
        &FUZZ_HANDLE,
        &notice,
    ) {
        let json = format!(
            r#"{{"v":1,"notice":"{}","handle":"{}"}}"#,
            b64_encode(&n),
            hex_encode(&FUZZ_HANDLE)
        );
        out.push(("push_open", "notice_ok", json.into_bytes()));
    }
    out.push((
        "push_open",
        "notice_bad",
        br#"{"v":1,"notice":"AQ","handle":"00"}"#.to_vec(),
    ));
    out.push(("push_open", "empty", Vec::new()));
    if let Some(ua) = webpush::public_of(&FUZZ_UA_PRIVATE)
        && let Some(body) = webpush::encrypt_with(
            &[7; 32],
            &[5; 16],
            &ua,
            &FUZZ_AUTH,
            b64_encode(&sealed).as_bytes(),
        )
    {
        out.push(("webpush_body", "body_ok", body.clone()));
        let mut t = body.clone();
        if let Some(b) = t.last_mut() {
            *b ^= 0x80;
        }
        out.push(("webpush_body", "body_tampered", t));
        out.push((
            "webpush_body",
            "header_only",
            body[..webpush::HEADER_LEN].to_vec(),
        ));
    }
    out
}
