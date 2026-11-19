//! Theme sync against the in-process fake sync server (the sync crate's
//! `testing::FakeSyncServer`, written from the services' `WIRE.md`): a
//! desktop (a plain `SyncClient` with its own key) uploads theme files and
//! its config and invites the phone; the phone joins by URI or at pairing,
//! reads, follows changes, refuses a rollback, never writes to the server,
//! and leaves.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crabitty_crypto::Identity;
use crabitty_grant::{Service, ServiceUrl};
use crabitty_pairing::{JoinUri, Secret, join_wrap};
use crabitty_relay_client::{Exchange, HttpRequest, Sequencer};
use crabitty_sync::testing::{Authorizer, FakeSyncServer, Shared};
use crabitty_sync::{SyncClient, SyncKey, blob_id, seal_blob};

use super::*;
use crate::api::MobileCore;
use crate::testing::{
    CoreEvent, ManualClock, MemoryKeyStore, RecordingCoreEvents, SoftwareSigner, TestTrust,
};

const T0: u64 = 1_800_000_000_000;
pub(super) const TIDEPOOL: &str = include_str!("../../../theme/themes/tidepool.toml");
pub(super) const ABYSSAL: &str = include_str!("../../../theme/themes/abyssal.toml");
pub(super) const CONFIG: &str =
    "theme = \"tidepool\"\n[font]\nsize = 14\n[sessiond]\nlisten = []\n";

/// The desktop agent's plaintext framing (Phase 6 spec 11.1).
pub(super) fn frame(name: &str, content: &[u8]) -> Vec<u8> {
    let mut out = vec![1];
    out.extend_from_slice(&u16::try_from(name.len()).unwrap().to_be_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(content);
    out
}

/// A desktop that holds `K_sync`.
pub(super) struct Desk {
    pub key: SyncKey,
    pub client: SyncClient,
    pub url: String,
}

impl Desk {
    pub(super) fn new(
        ex: Arc<dyn Exchange>,
        url: &str,
        clock: Arc<dyn crabitty_relay_client::Clock>,
    ) -> Self {
        let client = SyncClient::new(
            ex,
            ServiceUrl::parse(url, Service::Sync).unwrap(),
            Arc::new(Identity::generate().unwrap()),
            None,
            Arc::new(Sequencer::in_memory()),
        )
        .with_clock(clock);
        Self {
            key: SyncKey::generate(1).unwrap(),
            client,
            url: url.into(),
        }
    }

    /// Uploads `content` as `name`, version `cas + 1`.
    pub(super) fn put(&self, name: &str, cas: u64, content: &[u8]) {
        let id = blob_id(&self.key, name);
        let sealed = seal_blob(&self.key, &id, cas + 1, &frame(name, content)).unwrap();
        self.client.put(&self.key.ns, &id, cas, &sealed).unwrap();
    }

    pub(super) fn delete(&self, name: &str, live: u64) {
        let id = blob_id(&self.key, name);
        self.client.delete(&self.key.ns, &id, live).unwrap();
    }

    /// `sync invite`: the wrap in the mailbox and its URI.
    pub(super) fn invite(&self, now_ms: u64) -> String {
        let mailbox: [u8; 16] = crabitty_crypto::random().unwrap();
        let j: [u8; 32] = crabitty_crypto::random().unwrap();
        let wrap = join_wrap(&j, &mailbox, &self.key.ns, self.key.epoch, self.key.key());
        self.client
            .mailbox_put_in(&self.key.ns, &mailbox, &wrap)
            .unwrap();
        JoinUri {
            sync_url: self.url.clone(),
            mailbox_id: mailbox,
            join: Secret::new(&j),
            expires_ms: now_ms + 600_000,
        }
        .to_string()
    }
}

pub(super) struct Phone {
    pub core: Arc<MobileCore>,
    pub clock: Arc<ManualClock>,
    pub events: Arc<RecordingCoreEvents>,
    pub store: Arc<MemoryKeyStore>,
    pub dir: PathBuf,
}

impl Drop for Phone {
    fn drop(&mut self) {
        self.core.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Phone {
    pub(super) fn new(wall_ms: u64, ex: Arc<dyn Exchange>) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "msync-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let clock = Arc::new(ManualClock::new(wall_ms));
        let events = Arc::new(RecordingCoreEvents::default());
        let store = Arc::new(MemoryKeyStore::default());
        let core = MobileCore::with_clock(
            crate::testing::config(&dir),
            Arc::new(SoftwareSigner::default()),
            Arc::clone(&store) as Arc<dyn crate::api::PlatformKeyStore>,
            Arc::new(TestTrust::new(&[])),
            Arc::clone(&events) as Arc<dyn crate::api::CoreEvents>,
            Arc::clone(&clock) as Arc<dyn crate::api::rt::Clock>,
        )
        .unwrap();
        core.ctx().sync.set_test_exchange(Some(ex));
        Self {
            core,
            clock,
            events,
            store,
            dir,
        }
    }

    pub(super) fn ctx(&self) -> &Arc<Ctx> {
        self.core.ctx()
    }

    pub(super) fn themes_dir(&self) -> PathBuf {
        Path::new(&self.ctx().config.state_dir)
            .join("mobile")
            .join("themes")
    }

    pub(super) fn theme(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.themes_dir().join(name)).ok()
    }

    pub(super) fn module(&self) -> files::ModuleState {
        files::ModuleState::load(&Paths::of(self.ctx()).module)
            .unwrap()
            .unwrap()
    }

    pub(super) fn join(&self, uri: &str) -> Result<SyncInfo, CoreError> {
        sync_join(self.ctx(), uri.into()).wait(Duration::from_secs(20))
    }

    pub(super) fn now(&self) -> Result<SyncInfo, CoreError> {
        sync_now(self.ctx()).wait(Duration::from_secs(20))
    }
}

fn setup() -> (Arc<FakeSyncServer>, Desk, Phone) {
    let sclock = Arc::new(crabitty_relay_client::ManualClock::new(T0));
    let server = Arc::new(FakeSyncServer::new(sclock.clone(), Authorizer::None));
    let ex: Arc<dyn Exchange> = Arc::new(Shared(Arc::clone(&server)));
    let desk = Desk::new(Arc::clone(&ex), "http://127.0.0.1:9", sclock);
    let phone = Phone::new(T0, ex);
    (server, desk, phone)
}

fn methods(r: &[HttpRequest]) -> Vec<String> {
    r.iter().map(|q| q.method.clone()).collect()
}

#[test]
fn join_by_uri_reads_themes_and_the_theme_table_and_never_writes() {
    let (server, desk, phone) = setup();
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    desk.put("theme:abyssal.toml", 0, ABYSSAL.as_bytes());
    desk.put("config", 0, CONFIG.as_bytes());
    desk.put("plugin:io.example.x/hosts.toml", 0, b"x = 1\n");
    let uri = desk.invite(T0);
    let before = server.requests().len();
    assert!(!sync_info(phone.ctx()).joined);

    let info = phone.join(&uri).unwrap();
    assert!(info.joined);
    assert_eq!(info.themes, 2);
    assert_eq!(info.last_round_ms, Some(T0));
    assert_eq!(info.error, None);
    assert_eq!(phone.theme("tidepool.toml").as_deref(), Some(TIDEPOOL));
    assert_eq!(phone.theme("abyssal.toml").as_deref(), Some(ABYSSAL));
    let m = phone.module();
    assert_eq!(m.theme.as_deref(), Some("tidepool"));
    assert_eq!(m.font_size, Some(14.0));
    assert_eq!(m.url.as_deref(), Some("http://127.0.0.1:9"));
    assert_eq!(sync_info(phone.ctx()), info);
    assert!(
        phone
            .events
            .0
            .snapshot()
            .contains(&CoreEvent::Sync(info.clone()))
    );
    // The key is in the key store, nowhere in the files.
    let k_hex = crabitty_relay_client::encoding::hex_encode(desk.key.key());
    assert!(phone.store.contains_value(&k_hex));
    for f in ["device/sync.json", "mobile/theme-sync.json"] {
        let t = std::fs::read_to_string(Path::new(&phone.ctx().config.state_dir).join(f)).unwrap();
        assert!(!t.contains(&k_hex), "{f}");
    }
    // Read-only: the phone only ever sent GETs (mailbox, list, blobs).
    let phone_reqs = &server.requests()[before..];
    assert!(!phone_reqs.is_empty());
    assert!(
        methods(phone_reqs).iter().all(|m| m == "GET"),
        "{:?}",
        methods(phone_reqs)
    );
    // The mailbox entry was taken: the URI works once.
    assert!(matches!(phone.join(&uri), Err(CoreError::Expired { .. })));
}

#[test]
fn rounds_follow_changes_and_fetch_only_what_changed() {
    let (server, desk, phone) = setup();
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    desk.put("theme:abyssal.toml", 0, ABYSSAL.as_bytes());
    desk.put("config", 0, CONFIG.as_bytes());
    phone.join(&desk.invite(T0)).unwrap();

    // Nothing changed: one list, no blob fetched.
    let n = server.requests().len();
    phone.now().unwrap();
    let r = &server.requests()[n..];
    assert_eq!(
        r.len(),
        1,
        "{:?}",
        r.iter().map(HttpRequest::target).collect::<Vec<_>>()
    );
    assert!(r[0].target().ends_with("/blobs"));

    // The desktop edits one theme, deletes the other, adds one, and
    // switches to a pair of themes.
    let edited = format!("{TIDEPOOL}\n# edited\n");
    desk.put("theme:tidepool.toml", 1, edited.as_bytes());
    desk.delete("theme:abyssal.toml", 1);
    desk.put("theme:mine.toml", 0, ABYSSAL.as_bytes());
    desk.put(
        "config",
        1,
        b"[theme]\ndark = \"abyssal\"\nlight = \"tidepool\"\n",
    );
    phone.clock.advance(Duration::from_secs(60));
    let info = phone.now().unwrap();
    assert_eq!(info.themes, 2);
    assert_eq!(info.last_round_ms, Some(T0 + 60_000));
    assert_eq!(
        phone.theme("tidepool.toml").as_deref(),
        Some(edited.as_str())
    );
    assert_eq!(phone.theme("abyssal.toml"), None, "deleted on the desktop");
    assert_eq!(phone.theme("mine.toml").as_deref(), Some(ABYSSAL));
    let m = phone.module();
    assert_eq!(m.theme.as_deref(), Some("abyssal"));
    assert_eq!(m.theme_light.as_deref(), Some("tidepool"));
    assert_eq!(m.font_size, None);
    assert_eq!(m.themes, ["mine.toml", "tidepool.toml"]);
}

#[test]
fn hostile_blobs_are_skipped() {
    let (server, desk, phone) = setup();
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    // Not a theme, not a `.toml`, and a blob under another name's id.
    desk.put("theme:bad.toml", 0, b"this is not a theme");
    desk.put("theme:notes.txt", 0, TIDEPOOL.as_bytes());
    let id = blob_id(&desk.key, "theme:moved.toml");
    let sealed = seal_blob(
        &desk.key,
        &id,
        1,
        &frame("theme:other.toml", TIDEPOOL.as_bytes()),
    )
    .unwrap();
    desk.client.put(&desk.key.ns, &id, 0, &sealed).unwrap();
    // Garbage that does not open.
    let junk_id = [7u8; 16];
    server.rewind(&desk.key.ns, &junk_id, 1, {
        let mut b = vec![1u8];
        b.extend_from_slice(&[0u8; 40]);
        b
    });
    let info = phone.join(&desk.invite(T0)).unwrap();
    assert_eq!(info.themes, 1);
    assert_eq!(info.error, None);
    let names: Vec<String> = std::fs::read_dir(phone.themes_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["tidepool.toml"]);
}

#[test]
fn a_rollback_is_refused_and_nothing_is_written() {
    let (server, desk, phone) = setup();
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    let id = blob_id(&desk.key, "theme:tidepool.toml");
    let (v1, _) = desk.client.get(&desk.key.ns, &id).unwrap();
    desk.put("theme:tidepool.toml", 1, ABYSSAL.as_bytes());
    phone.join(&desk.invite(T0)).unwrap();
    assert_eq!(phone.theme("tidepool.toml").as_deref(), Some(ABYSSAL));
    // The server offers version 1 again.
    server.rewind(&desk.key.ns, &id, 1, v1);
    let e = phone.now().unwrap_err();
    assert!(matches!(e, CoreError::Refused { .. }), "{e:?}");
    assert_eq!(phone.theme("tidepool.toml").as_deref(), Some(ABYSSAL));
    let info = sync_info(phone.ctx());
    assert!(info.joined);
    assert!(info.error.is_some());
    // The floor survives a restart of the core (it is in sync.json).
    let ex: Arc<dyn Exchange> = Arc::new(Shared(Arc::clone(&server)));
    let again = Phone::new(T0, ex);
    std::fs::create_dir_all(&again.dir).unwrap();
    let copy = |f: &str| {
        let from = Path::new(&phone.ctx().config.state_dir).join(f);
        let to = Path::new(&again.ctx().config.state_dir).join(f);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(from, to).unwrap();
    };
    copy("device/sync.json");
    copy("mobile/theme-sync.json");
    let svc = super::engine::key_service();
    let name = super::engine::key_name(desk.key.epoch);
    crate::api::PlatformKeyStore::set(
        &*again.store,
        svc.clone(),
        name.clone(),
        crate::api::PlatformKeyStore::get(&*phone.store, svc, name)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(again.now(), Err(CoreError::Refused { .. })));
}

#[test]
fn joining_at_pairing_waits_for_the_service_url() {
    let (_server, desk, phone) = setup();
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    let inv_id: [u8; 16] = crabitty_crypto::random().unwrap();
    let j: [u8; 32] = crabitty_crypto::random().unwrap();
    let wrap = join_wrap(&j, &inv_id, &desk.key.ns, desk.key.epoch, desk.key.key());
    // A wrong secret is refused and joins nothing.
    let bad = crabitty_device_agent::JoinMaterial {
        j: Secret::new(&[9u8; 32]),
        inv_id,
        wrap: crabitty_session_client::SecretBytes(wrap.clone()),
    };
    assert!(matches!(
        join_from_pairing(phone.ctx(), bad),
        Err(CoreError::Invalid { .. })
    ));
    assert!(!sync_info(phone.ctx()).joined);
    let m = crabitty_device_agent::JoinMaterial {
        j: Secret::new(&j),
        inv_id,
        wrap: crabitty_session_client::SecretBytes(wrap),
    };
    let info = join_from_pairing(phone.ctx(), m).unwrap();
    assert!(info.joined);
    assert_eq!(info.last_round_ms, None);
    let e = phone.now().unwrap_err();
    assert!(e.to_string().contains("URL"), "{e}");
    assert!(sync_info(phone.ctx()).error.is_some());
    assert!(set_service_url(phone.ctx(), Some("not a url".into())).is_err());
    set_service_url(phone.ctx(), Some(desk.url.clone())).unwrap();
    let info = phone.now().unwrap();
    assert_eq!((info.themes, info.error), (1, None));
}

#[test]
fn leaving_forgets_the_key_the_state_and_the_themes() {
    let (_server, desk, phone) = setup();
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    phone.join(&desk.invite(T0)).unwrap();
    assert!(phone.theme("tidepool.toml").is_some());
    sync_leave(phone.ctx()).unwrap();
    assert_eq!(sync_info(phone.ctx()), SyncInfo::default());
    assert!(
        !phone
            .store
            .contains_value(&crabitty_relay_client::encoding::hex_encode(desk.key.key()))
    );
    assert!(phone.theme("tidepool.toml").is_none());
    let state = Path::new(&phone.ctx().config.state_dir);
    assert!(!state.join("device/sync.json").exists());
    assert!(!state.join("mobile/theme-sync.json").exists());
    assert!(matches!(phone.now(), Err(CoreError::Invalid { .. })));
    // Leaving twice is fine; joining again works with a new invitation.
    sync_leave(phone.ctx()).unwrap();
    assert!(phone.join(&desk.invite(T0)).unwrap().joined);
    // "Forget all hosts and keys" leaves too.
    phone.ctx().broadcast(&Signal::EverythingForgotten);
    assert!(!sync_info(phone.ctx()).joined);
}

#[test]
fn foreground_rounds_run_at_most_every_ten_minutes() {
    let (server, desk, phone) = setup();
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    phone.join(&desk.invite(T0)).unwrap();
    let lists = || {
        server
            .requests()
            .iter()
            .filter(|r| r.method == "GET" && r.target().ends_with("/blobs"))
            .count()
    };
    let wait_lists = |n: usize| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && lists() < n {
            std::thread::sleep(Duration::from_millis(10));
        }
        lists()
    };
    let base = lists();
    phone.clock.advance(Duration::from_secs(300));
    phone.core.on_foreground();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(lists(), base, "the join's round was 5 minutes ago");
    phone.clock.advance(Duration::from_secs(301));
    phone.core.on_foreground();
    assert_eq!(wait_lists(base + 1), base + 1);
    phone.core.on_foreground();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(lists(), base + 1);
}

#[test]
fn join_uris_are_checked_before_any_request() {
    let (server, desk, phone) = setup();
    let n = server.requests().len();
    assert!(matches!(
        phone.join("hello"),
        Err(CoreError::Invalid { .. })
    ));
    let mut u = JoinUri::parse(&desk.invite(T0)).unwrap();
    u.expires_ms = T0 - 1;
    assert!(matches!(
        phone.join(&u.to_string()),
        Err(CoreError::Expired { .. })
    ));
    // Only the desktop's own mailbox PUT reached the server.
    assert_eq!(server.requests().len(), n + 1);
}

#[test]
fn sync_requests_count_on_from_the_stored_seq() {
    let dir = std::env::temp_dir().join(format!("msync-seq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("sync-seq.json");
    let key = crabitty_crypto::KeyId([3; 16]);
    let s = files::FileSeqStore::new(path.clone());
    use crabitty_relay_client::SeqStore as _;
    assert_eq!(s.load(&key).unwrap(), 0);
    s.store(&key, 1).unwrap();
    s.store(&key, 2).unwrap();
    // A restart skips the numbers reserved but perhaps unused.
    let s2 = files::FileSeqStore::new(path.clone());
    assert_eq!(s2.load(&key).unwrap(), 1 + files::SEQ_BLOCK);
    std::fs::write(&path, b"{nope").unwrap();
    assert!(files::FileSeqStore::new(path).load(&key).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
