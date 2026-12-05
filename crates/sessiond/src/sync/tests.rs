//! The sync agent against the sync crate's in-process server: two desktops
//! join and converge, conflict copies, rollback refusal, rotation and
//! re-join, recovery codes, the grant renewal after `401`, the three
//! `400` cases, the transport rule of `SyncRotate`/`SyncRecovery`, the
//! persistent sequence counter and refused state files.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_crypto::{Identity, KeySigner, MemoryKeyStore};
use crabitty_grant::testing::{Claims, TestGrantKey};
use crabitty_grant::{Grant, Service};
use crabitty_relay_client::{
    Exchange, ExchangeError, HttpRequest, HttpResponse, ManualClock, RelayUrl,
};
use crabitty_session_proto::msg::{ControlMsg, ErrorCode, Role};
use crabitty_session_transport::{PeerInfo, PeerKind};
use crabitty_sync::testing::{Authorizer, FakeSyncServer, Shared};
use crabitty_sync::{SyncState, blob_id};

use super::*;
use crate::msg::SyncPort as _;

const T0: u64 = 1_800_000_000_000;
const URL: &str = "http://127.0.0.1:9";

/// A private temporary directory, removed on drop.
pub(super) struct TempDir(pub PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let r: [u8; 8] = crabitty_crypto::random().unwrap();
        let p = std::env::temp_dir().join(format!(
            "syncd-{tag}-{}-{}",
            std::process::id(),
            u64::from_le_bytes(r)
        ));
        std::fs::create_dir_all(&p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Exchanges onto one exchange.
pub(super) struct Pinned(pub Arc<dyn Exchange>);

impl crate::relay::exchange::Exchanges for Pinned {
    fn pinned(&self, _origin: &RelayUrl, _t: Duration) -> Arc<dyn Exchange> {
        Arc::clone(&self.0)
    }
}

/// An exchange that answers canned responses first, then forwards.
struct Scripted {
    next: Mutex<Vec<HttpResponse>>,
    inner: Arc<dyn Exchange>,
    seen: AtomicUsize,
}

impl Exchange for Scripted {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.seen.fetch_add(1, Ordering::SeqCst);
        let canned = {
            let mut n = self.next.lock().unwrap();
            (!n.is_empty()).then(|| n.remove(0))
        };
        match canned {
            Some(a) => Ok(a),
            None => self.inner.exchange(r),
        }
    }
}

fn answer(status: u16, code: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: format!("{{\"error\":\"{code}\"}}").into_bytes(),
    }
}

/// Grants minted by the test, renewals counted and scripted.
struct Grants {
    key: TestGrantKey,
    sub: crabitty_crypto::KeyId,
    clock: Arc<ManualClock>,
    current: Mutex<Option<Grant>>,
    renewals: AtomicUsize,
    refuse: Mutex<Option<String>>,
}

impl Grants {
    fn mint(&self, valid: bool) -> Grant {
        let now = self.clock.wall_ms() / 1000;
        let (iat, exp) = if valid {
            (now - 10, now + 3600)
        } else {
            (now - 7200, now - 3600)
        };
        Grant::parse(&self.key.sign(&Claims {
            svc: Service::Sync,
            sub: self.sub,
            acct: [0x11; 16],
            iat,
            exp,
            lim: std::collections::BTreeMap::new(),
        }))
        .unwrap()
    }
}

impl SyncGrants for Grants {
    fn current(&self) -> Option<Grant> {
        self.current.lock().unwrap().clone()
    }

    fn renew(&self) -> Renewal {
        self.renewals.fetch_add(1, Ordering::SeqCst);
        if let Some(r) = self.refuse.lock().unwrap().clone() {
            return Renewal::NotEntitled(r);
        }
        let g = self.mint(true);
        *self.current.lock().unwrap() = Some(g.clone());
        Renewal::Renewed(g)
    }
}

/// One desktop: config directory, state directory, key store, identity.
pub(super) struct Desk {
    pub dir: TempDir,
    pub svc: Arc<SyncService>,
    pub store: Arc<MemoryKeyStore>,
    pub conflicts: Arc<Mutex<Vec<(String, PathBuf)>>>,
}

impl Desk {
    pub(super) fn config(&self) -> PathBuf {
        self.dir.0.join("config").join("config.toml")
    }

    pub(super) fn theme(&self, name: &str) -> PathBuf {
        self.dir.0.join("config").join("themes").join(name)
    }

    pub(super) fn state(&self) -> SyncState {
        SyncState::load(&self.dir.0.join("state/device/sync.json")).unwrap()
    }

    fn write_config(&self, text: &str) {
        std::fs::create_dir_all(self.config().parent().unwrap()).unwrap();
        std::fs::write(self.config(), text).unwrap();
    }

    fn read_config(&self) -> String {
        std::fs::read_to_string(self.config()).unwrap_or_default()
    }
}

pub(super) struct Opts {
    pub exchange: Arc<dyn Exchange>,
    pub clock: Arc<ManualClock>,
    pub grants: Option<Arc<dyn SyncGrants>>,
    pub key: Option<Arc<Identity>>,
    pub dir: Option<TempDir>,
    pub url: String,
}

pub(super) fn desk(o: Opts, tag: &str) -> Desk {
    let dir = o.dir.unwrap_or_else(|| TempDir::new(tag));
    let cfg_dir = dir.0.join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let user = cfg_dir.join("config.toml");
    if !user.exists() {
        std::fs::write(
            &user,
            format!(
                "[sync]\nenabled = true\n\n[services]\nsync = \"{}\"\n\n[sessiond]\nhost_label = \"{tag}-host\"\n",
                o.url
            ),
        )
        .unwrap();
    }
    let sources = crabitty_config::Sources {
        system: None,
        user: Some(user),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let config = crabitty_config::load(&sources).unwrap().config;
    let store = Arc::new(MemoryKeyStore::default());
    let key = o
        .key
        .unwrap_or_else(|| Arc::new(Identity::generate().unwrap()));
    let conflicts = Arc::new(Mutex::new(Vec::new()));
    let mut so = SyncOptions::new(
        dir.0.join("state"),
        sources,
        config,
        Some(store.clone() as Arc<dyn crabitty_crypto::KeyStore>),
    );
    so.device_key = Some(key as Arc<dyn KeySigner>);
    so.exchanges = Some(Arc::new(Pinned(o.exchange)));
    so.grants = o.grants;
    so.clock = o.clock;
    so.background = false;
    let c = Arc::clone(&conflicts);
    so.on_conflict = Some(Arc::new(move |n: &str, p: &Path| {
        c.lock().unwrap().push((n.to_owned(), p.to_path_buf()));
    }));
    Desk {
        dir,
        svc: SyncService::start(so),
        store,
        conflicts,
    }
}

fn server() -> (Arc<FakeSyncServer>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(T0));
    (
        Arc::new(FakeSyncServer::new(clock.clone(), Authorizer::None)),
        clock,
    )
}

fn plain(srv: &Arc<FakeSyncServer>, clock: &Arc<ManualClock>, tag: &str) -> Desk {
    desk(
        Opts {
            exchange: Arc::new(Shared(srv.clone())),
            clock: clock.clone(),
            grants: None,
            key: None,
            dir: None,
            url: URL.into(),
        },
        tag,
    )
}

fn local_peer(kind: PeerKind) -> PeerInfo {
    PeerInfo {
        kind,
        admin: true,
        pid: None,
        uid: None,
        bridge_addr: None,
        device: None,
        role_ceiling: Role::ReadWrite,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: None,
        integrity: None,
    }
}

/// A second desktop joins the first through the mailbox (11.3), with the
/// control requests `sync invite` and `sync join` send (J3).
fn join(a: &Desk, b: &Desk) {
    let ControlMsg::SyncInviteUri { uri } = a
        .svc
        .answer(&local_peer(PeerKind::Local), ControlMsg::SyncInvite)
    else {
        panic!("no invitation")
    };
    assert!(crabitty_pairing::JoinUri::parse(&uri).is_ok());
    assert_eq!(
        b.svc
            .answer(&local_peer(PeerKind::Ssh), ControlMsg::SyncJoin { uri }),
        ControlMsg::Done
    );
}

#[test]
fn two_desktops_converge_and_keep_host_only_tables() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    let b = plain(&srv, &clock, "b");
    a.write_config(&format!(
        "[sync]\nenabled = true\n\n[services]\nsync = \"{URL}\"\n\n[sessiond]\nhost_label = \"canary-host-a\"\n\n[notify]\nlog_text = true\n"
    ));
    std::fs::create_dir_all(a.theme("x").parent().unwrap()).unwrap();
    std::fs::write(a.theme("mine.toml"), "# canary-theme\n").unwrap();
    let r = a.svc.round().unwrap();
    assert_eq!(r.uploaded, 2, "{r:?}");
    join(&a, &b);
    let r = b.svc.round().unwrap();
    assert!(r.applied >= 2, "{r:?}");
    let got = b.read_config();
    assert!(got.contains("log_text = true"), "{got}");
    assert!(got.contains("b-host"), "B keeps its own [sessiond]: {got}");
    assert!(!got.contains("canary-host-a"), "{got}");
    assert_eq!(
        std::fs::read_to_string(b.theme("mine.toml")).unwrap(),
        "# canary-theme\n"
    );
    // An edit on B reaches A; A keeps its own host-only table.
    let edited = got.replace("log_text = true", "log_text = false");
    b.write_config(&edited);
    b.svc.round().unwrap();
    a.svc.round().unwrap();
    let a_now = a.read_config();
    assert!(a_now.contains("log_text = false"), "{a_now}");
    assert!(a_now.contains("canary-host-a"), "{a_now}");
    // The server never saw a logical name, a host label or a theme text.
    for r in srv.requests() {
        let all = format!(
            "{} {:?} {}",
            r.url,
            r.headers,
            String::from_utf8_lossy(&r.body)
        );
        for needle in ["config", "theme:", "mine.toml", "canary"] {
            assert!(!all.contains(needle), "{needle} reached the server");
        }
    }
    // Both devices have the same epoch and namespace.
    assert_eq!(a.state().ns, b.state().ns);
    assert_eq!(a.svc.status().epoch, Some(1));
}

#[test]
fn a_simultaneous_edit_keeps_a_conflict_copy() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    let b = plain(&srv, &clock, "b");
    a.svc.round().unwrap();
    join(&a, &b);
    b.svc.round().unwrap();
    let base = a.read_config();
    a.write_config(&format!("{base}\n[notify]\nlog_text = true\n"));
    let b_base = b.read_config();
    b.write_config(&format!("{b_base}\n[notify]\ndefault_rules = false\n"));
    clock.advance(1000);
    a.svc.round().unwrap();
    let r = b.svc.round().unwrap();
    assert_eq!(r.conflicts, 1, "{r:?}");
    let got = b.read_config();
    assert!(got.contains("log_text = true"), "the remote wins: {got}");
    let copies = b.conflicts.lock().unwrap().clone();
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].0, "config");
    let copy = std::fs::read_to_string(&copies[0].1).unwrap();
    assert!(copy.contains("default_rules = false"), "{copy}");
    assert!(
        copies[0]
            .1
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("config.toml.conflict-")
    );
    // Counted once, then the count restarts.
    assert_eq!(b.svc.status().conflicts, 1);
    assert_eq!(b.svc.status().conflicts, 0);
    // The conflict copy is not a synced file (and themes ignore copies).
    let r = b.svc.round().unwrap();
    assert_eq!(r.uploaded, 0, "{r:?}");
}

#[test]
fn a_server_rollback_is_refused_and_nothing_is_applied() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    a.svc.round().unwrap();
    let text = a.read_config();
    for i in 0..2 {
        a.write_config(&format!(
            "{text}\n[notify]\nlong_command = \"{}s\"\n",
            20 + i
        ));
        a.svc.round().unwrap();
    }
    let st = a.state();
    let rec = st.record("config").unwrap().clone();
    assert_eq!(rec.version, 3);
    // The server goes back to an old sealed blob at version 2.
    let old = srv
        .requests()
        .into_iter()
        .filter(|r| r.method == "PUT" && r.url.contains("/blobs/"))
        .nth(1)
        .unwrap()
        .body;
    srv.rewind(&st.ns, &rec.id, 2, old);
    let before = a.read_config();
    let err = a.svc.round().unwrap_err();
    assert!(err.contains("offered version 2 after version 3"), "{err}");
    assert_eq!(a.read_config(), before);
    assert!(a.svc.status().error.unwrap().contains("refused"));
}

#[test]
fn rotation_needs_a_rejoin_and_the_old_namespace_is_gone() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    let b = plain(&srv, &clock, "b");
    std::fs::create_dir_all(a.theme("x").parent().unwrap()).unwrap();
    std::fs::write(a.theme("t.toml"), "# t\n").unwrap();
    a.svc.round().unwrap();
    join(&a, &b);
    b.svc.round().unwrap();
    let old = a.state();
    let old_code = a.svc.recovery_code().unwrap();
    a.svc.rotate().unwrap();
    let new = a.state();
    assert_eq!(new.epoch, 2);
    assert_ne!(new.ns, old.ns);
    for r in &old.blobs {
        assert_eq!(srv.version(&old.ns, &r.id), None, "old blobs deleted");
    }
    for r in &new.blobs {
        assert_eq!(srv.version(&new.ns, &r.id), Some(1));
    }
    assert!(a.store.get(&key_service(), &key_name(1)).unwrap().is_none());
    assert!(a.store.get(&key_service(), &key_name(2)).unwrap().is_some());
    // The new recovery code carries the new key; the old one no longer
    // matches.
    let code = a.svc.recovery_code().unwrap();
    assert_ne!(*code, *old_code);
    let (ns, epoch, _) = crabitty_pairing::recovery_code_decode(&code).unwrap();
    assert_eq!((ns, epoch), (new.ns, 2));
    // B re-joins through the mailbox and sees A's files.
    std::fs::remove_file(b.theme("t.toml")).unwrap();
    join(&a, &b);
    b.svc.round().unwrap();
    assert_eq!(b.svc.status().epoch, Some(2));
    assert!(b.theme("t.toml").exists());
}

#[test]
fn a_recovery_code_restores_the_key_on_a_fresh_device() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    let text = format!("{}\n[notify]\nlog_text = true\n", a.read_config());
    a.write_config(&text);
    a.svc.round().unwrap();
    let code = a.svc.recovery_code().unwrap();
    let c = plain(&srv, &clock, "c");
    c.svc.recover(&code).unwrap();
    c.svc.round().unwrap();
    assert!(c.read_config().contains("log_text = true"));
    assert!(c.svc.recover("not-a-code").is_err());
}

#[test]
fn join_material_round_trips_for_a_pairing_with_join() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    a.svc.round().unwrap();
    let inv: [u8; 16] = [7; 16];
    let (j, wrap) = a.svc.join_material(&inv).unwrap();
    assert!(wrap.len() <= 256);
    let b = plain(&srv, &clock, "b");
    assert!(
        b.svc.adopt_join_wrap(&j, &[8; 16], &wrap).is_err(),
        "bound to the invitation"
    );
    b.svc.adopt_join_wrap(&j, &inv, &wrap).unwrap();
    assert_eq!(b.state().ns, a.state().ns);
    // Neither the wrap nor j is kept anywhere on B but the key itself.
    assert!(!b.store.any_value_contains(&wrap));
    assert!(!b.store.any_value_contains(&j[..]));
}

#[test]
fn a_local_delete_is_shared_but_a_remote_delete_never_removes_a_file() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    let b = plain(&srv, &clock, "b");
    std::fs::create_dir_all(a.theme("x").parent().unwrap()).unwrap();
    std::fs::write(a.theme("gone.toml"), "# gone\n").unwrap();
    a.svc.round().unwrap();
    join(&a, &b);
    b.svc.round().unwrap();
    assert!(b.theme("gone.toml").exists());
    std::fs::remove_file(a.theme("gone.toml")).unwrap();
    assert_eq!(a.svc.round().unwrap().deleted, 1);
    let r = b.svc.round().unwrap();
    assert_eq!(r.remote_gone, 1, "{r:?}");
    assert!(b.theme("gone.toml").exists(), "kept on the server's word");
    // An edit on B re-creates it above the tombstone.
    std::fs::write(b.theme("gone.toml"), "# back\n").unwrap();
    assert_eq!(b.svc.round().unwrap().uploaded, 1);
    a.svc.round().unwrap();
    assert_eq!(
        std::fs::read_to_string(a.theme("gone.toml")).unwrap(),
        "# back\n"
    );
}

#[test]
fn a_401_renews_the_grant_once_and_retries() {
    let clock = Arc::new(ManualClock::new(T0));
    let gk = TestGrantKey::generate();
    let srv = Arc::new(FakeSyncServer::new(
        clock.clone(),
        Authorizer::Grants {
            grant_key: gk.public(),
        },
    ));
    let key = Arc::new(Identity::generate().unwrap());
    let grants = Arc::new(Grants {
        key: gk,
        sub: key.key_id(),
        clock: clock.clone(),
        current: Mutex::new(None),
        renewals: AtomicUsize::new(0),
        refuse: Mutex::new(None),
    });
    // An expired grant: the server answers 401, the agent renews.
    *grants.current.lock().unwrap() = Some(grants.mint(false));
    let a = desk(
        Opts {
            exchange: Arc::new(Shared(srv.clone())),
            clock: clock.clone(),
            grants: Some(grants.clone()),
            key: Some(key.clone()),
            dir: None,
            url: URL.into(),
        },
        "a",
    );
    a.svc.round().unwrap();
    assert_eq!(grants.renewals.load(Ordering::SeqCst), 1);
    a.svc.round().unwrap();
    assert_eq!(
        grants.renewals.load(Ordering::SeqCst),
        1,
        "a valid grant is kept"
    );
    // Deny-listed: 401, the grant endpoint says not_entitled; one renewal
    // per round, never a loop.
    srv.deny(key.key_id());
    *grants.refuse.lock().unwrap() = Some("TESTKEY-free reason".into());
    let err = a.svc.round().unwrap_err();
    assert!(err.contains("not entitled"), "{err}");
    assert_eq!(grants.renewals.load(Ordering::SeqCst), 2);
    let st = a.svc.status();
    assert!(st.error.unwrap().contains("not entitled"));
}

#[test]
fn the_three_bad_request_cases_stop_the_round_without_a_retry() {
    let (srv, clock) = server();
    let scripted = Arc::new(Scripted {
        next: Mutex::new(Vec::new()),
        inner: Arc::new(Shared(srv.clone())),
        seen: AtomicUsize::new(0),
    });
    let a = desk(
        Opts {
            exchange: scripted.clone(),
            clock: clock.clone(),
            grants: None,
            key: None,
            dir: None,
            url: URL.into(),
        },
        "a",
    );
    a.svc.round().unwrap();
    // `If-Version` on a route without it, a repeated header, a body of
    // another type: the server's three 400s all read `bad_request`.
    for _case in 0..3 {
        scripted
            .next
            .lock()
            .unwrap()
            .push(answer(400, "bad_request"));
        let before = scripted.seen.load(Ordering::SeqCst);
        let err = a.svc.round().unwrap_err();
        assert!(err.contains("fault in this client"), "{err}");
        assert_eq!(scripted.seen.load(Ordering::SeqCst), before + 1, "no retry");
    }
    // A 400 on an upload stops the round too.
    let text = format!("{}\n[notify]\nlog_text = true\n", a.read_config());
    a.write_config(&text);
    {
        let mut n = scripted.next.lock().unwrap();
        n.push(HttpResponse {
            status: 200,
            headers: vec![],
            body: br#"{"blobs":[]}"#.to_vec(),
        });
        n.push(answer(400, "bad_request"));
    }
    let err = a.svc.round().unwrap_err();
    assert!(err.contains("bad_request"), "{err}");
    // Other refusals have their own words; none repeats the server.
    scripted.next.lock().unwrap().push(answer(403, "forbidden"));
    assert!(a.svc.round().unwrap_err().contains("another account"));
    scripted.next.lock().unwrap().push(answer(429, "limited"));
    assert!(a.svc.round().unwrap_err().contains("limits"));
    // And a normal round afterwards works.
    a.svc.round().unwrap();
}

#[test]
fn rotate_and_recovery_never_answer_a_network_peer() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    a.svc.round().unwrap();
    for kind in [PeerKind::Tls, PeerKind::Broker] {
        for c in [
            ControlMsg::SyncRotate,
            ControlMsg::SyncRecovery,
            ControlMsg::SyncInvite,
            ControlMsg::SyncJoin { uri: "x".into() },
        ] {
            match a.svc.answer(&local_peer(kind), c) {
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                } => {}
                other => panic!("{other:?}"),
            }
        }
    }
    match a
        .svc
        .answer(&local_peer(PeerKind::Local), ControlMsg::SyncRecovery)
    {
        ControlMsg::RecoveryCode { recovery_code } => {
            assert!(recovery_code.len() <= 128);
            let (ns, epoch, _) = crabitty_pairing::recovery_code_decode(&recovery_code).unwrap();
            assert_eq!((ns, epoch), (a.state().ns, 1));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        a.svc
            .answer(&local_peer(PeerKind::Ssh), ControlMsg::SyncNow),
        ControlMsg::Done
    );
    assert_eq!(
        a.svc
            .answer(&local_peer(PeerKind::Ssh), ControlMsg::SyncRotate),
        ControlMsg::Done
    );
    match a
        .svc
        .answer(&local_peer(PeerKind::Tls), ControlMsg::SyncStatus)
    {
        ControlMsg::SyncStatusReply(s) => {
            assert!(s.enabled);
            assert_eq!(s.epoch, Some(2));
            assert!(s.last_sync_ms.is_some());
            assert!(s.error.is_none(), "{:?}", s.error);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        a.svc
            .answer(&local_peer(PeerKind::Local), ControlMsg::DaemonInfo),
        ControlMsg::Error {
            code: ErrorCode::Protocol,
            ..
        }
    ));
}

#[test]
fn a_disabled_or_unconfigured_device_makes_no_request() {
    let (srv, clock) = server();
    let dir = TempDir::new("off");
    std::fs::create_dir_all(dir.0.join("config")).unwrap();
    std::fs::write(
        dir.0.join("config/config.toml"),
        "[sync]\nenabled = false\n",
    )
    .unwrap();
    let a = desk(
        Opts {
            exchange: Arc::new(Shared(srv.clone())),
            clock: clock.clone(),
            grants: None,
            key: None,
            dir: Some(dir),
            url: URL.into(),
        },
        "off",
    );
    match a
        .svc
        .answer(&local_peer(PeerKind::Local), ControlMsg::SyncNow)
    {
        ControlMsg::Error { message, .. } => assert!(message.contains("not enabled")),
        other => panic!("{other:?}"),
    }
    match a
        .svc
        .answer(&local_peer(PeerKind::Local), ControlMsg::SyncRecovery)
    {
        ControlMsg::Error {
            code: ErrorCode::NotFound,
            ..
        } => {}
        other => panic!("{other:?}"),
    }
    assert!(srv.requests().is_empty());
    // Enabled without a service URL: still nothing on the network.
    std::fs::write(a.config(), "[sync]\nenabled = true\n").unwrap();
    a.svc.config_changed();
    assert!(a.svc.round().unwrap_err().contains("services.sync"));
    assert!(srv.requests().is_empty());
}

#[test]
fn the_sequence_counter_survives_a_restart() {
    let (srv, clock) = server();
    let key = Arc::new(Identity::generate().unwrap());
    let a = desk(
        Opts {
            exchange: Arc::new(Shared(srv.clone())),
            clock: clock.clone(),
            grants: None,
            key: Some(key.clone()),
            dir: None,
            url: URL.into(),
        },
        "a",
    );
    a.svc.round().unwrap();
    a.svc.round().unwrap();
    // A restarted daemon: same state, same key store contents, same key.
    let Desk { dir, store, .. } = a;
    let k1 = store.get(&key_service(), &key_name(1)).unwrap().unwrap();
    let b = desk(
        Opts {
            exchange: Arc::new(Shared(srv.clone())),
            clock: clock.clone(),
            grants: None,
            key: Some(key),
            dir: Some(dir),
            url: URL.into(),
        },
        "a",
    );
    b.store.put(&key_service(), &key_name(1), &k1).unwrap();
    b.svc.round().unwrap();
    let seq: serde_json::Value = serde_json::from_slice(
        &std::fs::read(b.dir.0.join("state/device").join(seq::SEQ_FILE)).unwrap(),
    )
    .unwrap();
    assert!(seq["seq"].as_object().unwrap().len() == 1);
}

#[test]
fn a_damaged_state_file_keeps_sync_off_and_is_not_repaired() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    a.svc.round().unwrap();
    let Desk { dir, store, .. } = a;
    let path = dir.0.join("state/device/sync.json");
    std::fs::write(&path, b"{not json").unwrap();
    let b = desk(
        Opts {
            exchange: Arc::new(Shared(srv.clone())),
            clock: clock.clone(),
            grants: None,
            key: None,
            dir: Some(dir),
            url: URL.into(),
        },
        "a",
    );
    let k1 = store.get(&key_service(), &key_name(1)).unwrap().unwrap();
    b.store.put(&key_service(), &key_name(1), &k1).unwrap();
    assert!(b.svc.round().is_err());
    assert!(b.svc.status().error.is_some());
    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
}

#[test]
fn a_blob_moved_to_another_name_is_refused() {
    let (srv, clock) = server();
    let a = plain(&srv, &clock, "a");
    std::fs::create_dir_all(a.theme("x").parent().unwrap()).unwrap();
    std::fs::write(a.theme("one.toml"), "# one\n").unwrap();
    a.svc.round().unwrap();
    let st = a.state();
    let one = st.record("theme:one.toml").unwrap().clone();
    let cfg = st.record("config").unwrap().clone();
    // The server serves the theme's sealed blob as the config's: the AAD
    // binds the id, so it does not open.
    let theme_blob = srv
        .requests()
        .into_iter()
        .find(|r| {
            r.method == "PUT"
                && r.url
                    .ends_with(&crabitty_relay_client::encoding::hex_encode(&one.id))
        })
        .unwrap()
        .body;
    srv.rewind(&st.ns, &cfg.id, cfg.version + 1, theme_blob);
    let before = a.read_config();
    let r = a.svc.round().unwrap();
    assert!(!r.problems.is_empty());
    assert_eq!(a.read_config(), before);
    assert_eq!(blob_id(&SyncKeyFor::key(&a), "config"), cfg.id);
}

/// The current key of a desk, for id checks.
struct SyncKeyFor;

impl SyncKeyFor {
    fn key(d: &Desk) -> crabitty_sync::SyncKey {
        let st = d.state();
        let k = d
            .store
            .get(&key_service(), &key_name(st.epoch))
            .unwrap()
            .unwrap();
        crabitty_sync::SyncKey::new(k.try_into().unwrap(), st.epoch, st.ns)
    }
}

#[test]
fn the_plaintext_frame_binds_the_name() {
    let k = crabitty_sync::SyncKey::new([3; 32], 1, [4; 16]);
    let id = blob_id(&k, "theme:a.toml");
    let p = engine::frame("theme:a.toml", b"x").unwrap();
    let (l, c) = engine::unframe(&k, &id, &p).unwrap();
    assert_eq!(
        (l.to_string(), c),
        ("theme:a.toml".to_owned(), b"x".to_vec())
    );
    assert!(engine::unframe(&k, &blob_id(&k, "config"), &p).is_err());
    assert!(engine::unframe(&k, &id, &p[..2]).is_err());
    let mut bad = p.clone();
    bad[0] = 2;
    assert!(engine::unframe(&k, &id, &bad).is_err());
    assert!(engine::frame("config", &vec![0; crabitty_sync::MAX_PLAINTEXT]).is_err());
    // Any byte string never panics.
    for n in 0..64usize {
        let v: Vec<u8> = (0..n).map(|i| (i * 37 + n) as u8).collect();
        let _ = engine::unframe(&k, &id, &v);
    }
}

#[test]
fn a_local_change_wakes_the_timer_after_the_debounce() {
    let (srv, clock) = server();
    let dir = TempDir::new("timer");
    let cfg_dir = dir.0.join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let user = cfg_dir.join("config.toml");
    std::fs::write(
        &user,
        format!("[sync]\nenabled = true\n\n[services]\nsync = \"{URL}\"\n"),
    )
    .unwrap();
    let sources = crabitty_config::Sources {
        system: None,
        user: Some(user.clone()),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let config = crabitty_config::load(&sources).unwrap().config;
    let mut so = SyncOptions::new(
        dir.0.join("state"),
        sources,
        config,
        Some(Arc::new(MemoryKeyStore::default())),
    );
    so.device_key = Some(Arc::new(Identity::generate().unwrap()));
    so.exchanges = Some(Arc::new(Pinned(Arc::new(Shared(srv.clone())))));
    so.clock = clock;
    so.debounce = Duration::from_millis(30);
    let svc = SyncService::start(so);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while svc.status().last_sync_ms.is_none() {
        assert!(std::time::Instant::now() < deadline, "no first round");
        std::thread::sleep(Duration::from_millis(10));
    }
    let n = srv.requests().len();
    std::fs::write(
        &user,
        format!(
            "[sync]\nenabled = true\n\n[services]\nsync = \"{URL}\"\n\n[notify]\nlog_text = true\n"
        ),
    )
    .unwrap();
    svc.config_changed();
    while !srv.requests().iter().skip(n).any(|r| r.method == "PUT") {
        assert!(
            std::time::Instant::now() < deadline,
            "the change was not sent"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    svc.stop();
}

#[test]
fn the_exchange_is_pinned_to_the_sync_origin() {
    let (srv, clock) = server();
    let pins = Arc::new(Mutex::new(Vec::<String>::new()));
    struct Rec(Arc<FakeSyncServer>, Arc<Mutex<Vec<String>>>);
    impl crate::relay::exchange::Exchanges for Rec {
        fn pinned(&self, origin: &RelayUrl, _t: Duration) -> Arc<dyn Exchange> {
            self.1.lock().unwrap().push(format!("relay {origin:?}"));
            Arc::new(Shared(self.0.clone()))
        }
        fn pinned_sync(&self, origin: &RelayUrl, _t: Duration) -> Arc<dyn Exchange> {
            self.1.lock().unwrap().push(format!("sync {origin:?}"));
            Arc::new(Shared(self.0.clone()))
        }
    }
    let dir = TempDir::new("pin");
    std::fs::create_dir_all(dir.0.join("config")).unwrap();
    let user = dir.0.join("config/config.toml");
    std::fs::write(
        &user,
        "[sync]\nenabled = true\n\n[services]\nsync = \"http://127.0.0.1:9/base/\"\n",
    )
    .unwrap();
    let sources = crabitty_config::Sources {
        system: None,
        user: Some(user),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let config = crabitty_config::load(&sources).unwrap().config;
    let mut so = SyncOptions::new(
        dir.0.join("state"),
        sources,
        config,
        Some(Arc::new(MemoryKeyStore::default())),
    );
    so.device_key = Some(Arc::new(Identity::generate().unwrap()));
    so.exchanges = Some(Arc::new(Rec(srv.clone(), pins.clone())));
    so.clock = clock;
    so.background = false;
    let svc = SyncService::start(so);
    let _ = svc.round();
    let p = pins.lock().unwrap().clone();
    // Built again after the first key was made (a new namespace starts a
    // new client); always the sync path, always the URL's origin.
    assert!(!p.is_empty());
    for x in &p {
        assert!(x.starts_with("sync "), "{p:?}");
        assert!(x.contains("origin: \"http://127.0.0.1:9\""), "{p:?}");
    }
}
