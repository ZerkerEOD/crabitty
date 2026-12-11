//! Unit tests of the device registry service (supporter-services spec
//! 4, 7, 27.3 row DEVICES): the registry service and its refused file,
//! roles into `PeerInfo`, `DevicesList` for non-admins, invitations and
//! pairing in both forms (proof, burn, expiry, five failures), the
//! unpaired path, the SSH bootstrap, the revocation callback, device and
//! daemon key rotation, join wraps, `DaemonInfo`, `IdentityRequest2` and
//! the access-log kinds.
//!
//! Every test but [`pairing_over_a_real_tls_handshake`] uses a fake
//! exporter (an HMAC of the label under a per-connection seed: equal on
//! "both ends", different per connection); that one runs the 5.1
//! handshake over loopback TCP with the session-tls crate.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crabitty_broker_client::Ticket;
use crabitty_crypto::{Identity, KeyStore, MemoryKeyStore, hmac_sha256};
use crabitty_pairing::{PairUri, Registry, pair_proof, pair_proof_short, short_form, short_inv_id};
use crabitty_session_proto::msg::{
    BrokerState, ControlMsg, DeviceRole, ErrorCode, IdentityWhich, InviteVia, Platform,
    ProofPurpose, Role,
};
use crabitty_session_transport::{PeerInfo, PeerKind};

use super::pairing::{FAILURES_MAX, Invite, URI_BUILT_MAX};
use super::*;
use crate::msg::{BrokerPort, ConnId, DevicesPort, ExporterSource, KeyId};

const T0: u64 = 1_763_300_000_000;

// ------------------------------------------------------------------ fakes

/// A connection's exporter: equal at both ends of one connection,
/// different for another.
struct FakeExporter([u8; 32]);

impl FakeExporter {
    fn new() -> Self {
        Self(crabitty_crypto::random().unwrap())
    }
}

impl ExporterSource for FakeExporter {
    fn exporter(&self, label: &str, context: Option<&[u8]>) -> Option<[u8; 32]> {
        let mut m = label.as_bytes().to_vec();
        m.push(0);
        m.extend_from_slice(context.unwrap_or_default());
        Some(hmac_sha256(&self.0, &m))
    }
}

/// Mobile spec 18.3: the `on_notify_epoch` listeners (the relay's re-seal,
/// a synchronous round trip) run when the epoch a device is sealed with
/// changes, after the save, and only then. Broken, this shows the re-seal
/// running for a new epoch recorded while the previous one still seals
/// (an announcement that waits for a relay round trip that changes
/// nothing), or not running at the acknowledgement that moves the sealing
/// epoch, or for a refused advance.
#[test]
fn the_reseal_listeners_run_when_the_sealing_epoch_changes() {
    let f = Fixture::new();
    let dev = Identity::generate().unwrap();
    let _ = add(&f, &dev, DeviceRole::ReadWrite);
    let id = dev.key_id();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    f.svc
        .on_notify_epoch(Arc::new(move |e: &crabitty_pairing::DeviceEntry| {
            s.lock()
                .unwrap()
                .push((e.key_id(), e.notify_epoch, e.sealing_epoch()));
        }));
    let sealing = |f: &Fixture| f.svc.registry().lookup(&id).unwrap().sealing_epoch();
    // Added over a local transport: no notify key (epoch 0). Epoch 1 is
    // the first one anything is sealed with.
    assert_eq!(f.svc.registry().lookup(&id).unwrap().notify_epoch, 0);
    f.svc.set_notify_epoch(&id, 1).unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![(id, 1, 1)]);
    // Acknowledging epoch 1 changes nothing that is sealed.
    assert!(f.svc.ack_notify_epoch(&id, 1).unwrap());
    assert_eq!(seen.lock().unwrap().len(), 1);
    // From acknowledged 1 to 2: 1 still seals; nothing runs.
    f.svc.set_notify_epoch(&id, 2).unwrap();
    assert_eq!(sealing(&f), 1);
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(f.svc.registry().lookup(&id).unwrap().notify_epoch, 2);
    // Refused (not forward): nothing runs.
    assert!(f.svc.set_notify_epoch(&id, 2).is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    // The acknowledgement of 2 moves the sealing epoch: the re-seal runs.
    assert!(f.svc.ack_notify_epoch(&id, 2).unwrap());
    assert_eq!(seen.lock().unwrap()[1..], [(id, 2, 2)]);
    // A device that never acknowledges (an older client): from 2 to 3 the
    // sealing epoch stays 2, from 3 to 4 it moves to 3.
    f.svc.set_notify_epoch(&id, 3).unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    f.svc.set_notify_epoch(&id, 4).unwrap();
    assert_eq!(seen.lock().unwrap()[2..], [(id, 4, 3)]);
}

#[derive(Default)]
struct Recorder(Mutex<Vec<DeviceLogRecord>>);

impl DeviceLog for Recorder {
    fn record(&self, r: DeviceLogRecord) {
        self.0.lock().unwrap().push(r);
    }
}

impl Recorder {
    fn kinds(&self) -> Vec<DeviceLogKind> {
        self.0.lock().unwrap().iter().map(|r| r.kind).collect()
    }
    fn all_text(&self) -> String {
        format!("{:?}", self.0.lock().unwrap())
    }
}

/// A broker link that is registered and signs tickets with its own key.
struct FakeBroker {
    key: Identity,
    denied: Mutex<Vec<[u8; 16]>>,
    issued: Mutex<Vec<Ticket>>,
}

impl FakeBroker {
    fn new() -> Self {
        Self {
            key: Identity::generate().unwrap(),
            denied: Mutex::new(Vec::new()),
            issued: Mutex::new(Vec::new()),
        }
    }
}

impl BrokerPort for FakeBroker {
    fn state(&self) -> BrokerState {
        BrokerState::Registered {
            routing_id: [7; 16],
        }
    }
    fn ticket(&self, _device: &KeyId) -> Option<(Ticket, String)> {
        let t = Ticket::sign(&self.key, 0, [7; 16], T0 + 3_600_000).ok()?;
        self.issued.lock().unwrap().push(t);
        Some((t, "https://broker.example/v1".into()))
    }
    fn deny(&self, tids: Vec<[u8; 16]>) {
        self.denied.lock().unwrap().extend(tids);
    }
    fn counters(&self) -> crabitty_session_proto::msg::DaemonCounters {
        crabitty_session_proto::msg::DaemonCounters {
            auth_failures: 20,
            rate_limited: 30,
            unpaired_closed: 40,
        }
    }
    fn reconfigure(&self, _cfg: &crabitty_config::Config) {}
    fn stop(&self) {}
}

struct Listen;

impl ListenInfo for Listen {
    fn address(&self) -> Option<String> {
        Some("100.64.0.7:7420".into())
    }
    fn endpoints(&self) -> Vec<String> {
        vec!["100.64.0.7:7420".into()]
    }
    fn counters(&self) -> crabitty_session_proto::msg::DaemonCounters {
        crabitty_session_proto::msg::DaemonCounters {
            auth_failures: 2,
            rate_limited: 3,
            unpaired_closed: 4,
        }
    }
}

struct Fixture {
    svc: Arc<DeviceService>,
    dir: std::path::PathBuf,
    store: Arc<MemoryKeyStore>,
    clock: Arc<AtomicU64>,
    log: Arc<Recorder>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    fn new() -> Self {
        Self::in_dir(crate::testing::private_root().unwrap(), true)
    }

    fn in_dir(dir: std::path::PathBuf, listen: bool) -> Self {
        let store = Arc::new(MemoryKeyStore::default());
        let clock = Arc::new(AtomicU64::new(T0));
        let log = Arc::new(Recorder::default());
        let mut o = DeviceOptions::new(dir.clone(), Some(store.clone() as Arc<dyn KeyStore>));
        o.daemon_name = "build box".into();
        o.app_version = "1.2.3".into();
        o.log = Some(log.clone());
        o.listen = listen.then(|| Arc::new(Listen) as Arc<dyn ListenInfo>);
        o.clock = {
            let c = clock.clone();
            Arc::new(move || c.load(Ordering::SeqCst))
        };
        o.tick = None;
        Self {
            svc: DeviceService::start(o),
            dir,
            store,
            clock,
            log,
        }
    }

    fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn ask(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg {
        self.svc.answer(peer, ConnId(1), c, None)
    }

    fn invite(&self, role: DeviceRole) -> ControlMsg {
        self.ask(
            &local(),
            ControlMsg::InviteCreate {
                role,
                ttl_s: 120,
                via: InviteVia {
                    tls: true,
                    broker: false,
                },
                join: false,
            },
        )
    }

    fn daemon_key(&self) -> Arc<Identity> {
        self.svc.inner.o.daemon_keys.current(true).unwrap()
    }
}

fn local() -> PeerInfo {
    PeerInfo {
        kind: PeerKind::Local,
        admin: true,
        pid: Some(1),
        uid: Some(1000),
        bridge_addr: None,
        device: None,
        role_ceiling: Role::ReadWrite,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: Some(crabitty_session_transport::AccountId::Uid(1000)),
        integrity: None,
    }
}

fn ssh() -> PeerInfo {
    PeerInfo {
        kind: PeerKind::Ssh,
        ..local()
    }
}

/// What a TLS connection's transport says before the registry lookup.
fn unpaired() -> PeerInfo {
    PeerInfo {
        kind: PeerKind::Tls,
        admin: false,
        pid: None,
        uid: None,
        bridge_addr: Some("100.64.0.9:50000".into()),
        device: None,
        role_ceiling: Role::ReadOnly,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: None,
        integrity: None,
    }
}

fn add(f: &Fixture, key: &Identity, role: DeviceRole) -> PeerInfo {
    let r = f.ask(
        &local(),
        ControlMsg::DeviceAdd {
            public: key.public().sec1().to_vec(),
            name: "phone".into(),
            platform: Platform::Android,
            role,
        },
    );
    assert_eq!(r, ControlMsg::Done);
    let e = f.svc.registry().lookup(&key.key_id()).unwrap().clone();
    device_peer(PeerKind::Tls, None, &e)
}

fn pair_req(inv_id: [u8; 16], proof: [u8; 32]) -> ControlMsg {
    ControlMsg::PairRequest {
        inv_id,
        name: "new\u{202e}phone".into(),
        platform: Platform::Ios,
        install_id: [9; 16],
        proof,
    }
}

fn invitation(m: &ControlMsg) -> ([u8; 16], [u8; 32]) {
    match m {
        ControlMsg::Invitation { inv_id, secret, .. } => (*inv_id, *secret),
        other => panic!("not an invitation: {other:?}"),
    }
}

fn refused(m: &ControlMsg) -> bool {
    matches!(m, ControlMsg::Error { code: ErrorCode::Forbidden, message, .. } if message == "pairing refused")
}

/// A full-form proof of `device` over connection `x`.
fn full(inv: ([u8; 16], [u8; 32]), device: &Identity, x: &FakeExporter) -> ControlMsg {
    let e = x.exporter("pair v1", None).unwrap();
    pair_req(inv.0, pair_proof(&inv.1, &inv.0, &device.public(), &e))
}

// ------------------------------------------------------- registry service

#[test]
fn an_absent_registry_is_empty_and_changes_are_saved() {
    let f = Fixture::new();
    assert!(f.svc.refused().is_none());
    assert!(f.svc.registry().devices.is_empty());
    let k = Identity::generate().unwrap();
    add(&f, &k, DeviceRole::ReadOnly);
    let on_disk = Registry::load(&f.dir.join(DEVICES_FILE)).unwrap();
    assert!(on_disk.lookup(&k.key_id()).is_some());
    // A second service over the same directory reads it back.
    let again = Fixture::in_dir(f.dir.clone(), false);
    assert!(again.svc.registry().lookup(&k.key_id()).is_some());
}

#[cfg(unix)]
#[test]
fn a_refused_registry_keeps_everything_off_and_is_never_repaired() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = crate::testing::private_root().unwrap();
    let path = dir.join(DEVICES_FILE);
    // Planted: readable by others.
    std::fs::write(&path, b"{\"v\":1}").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let before = std::fs::read(&path).unwrap();
    let f = Fixture::in_dir(dir, true);
    assert!(f.svc.refused().is_some(), "a planted file is refused");
    let k = Identity::generate().unwrap();
    assert_eq!(f.svc.lookup(&k.public()), None);
    let r = f.ask(
        &local(),
        ControlMsg::DeviceAdd {
            public: k.public().sec1().to_vec(),
            name: "x".into(),
            platform: Platform::Linux,
            role: DeviceRole::Admin,
        },
    );
    assert!(matches!(
        r,
        ControlMsg::Error {
            code: ErrorCode::Failed,
            ..
        }
    ));
    assert!(matches!(
        f.invite(DeviceRole::ReadWrite),
        ControlMsg::Error {
            code: ErrorCode::Failed,
            ..
        }
    ));
    let x = FakeExporter::new();
    let (m, p) = f
        .svc
        .pair(&k.public(), &unpaired(), pair_req([1; 16], [0; 32]), &x);
    assert!(refused(&m) && p.is_none());
    assert_eq!(std::fs::read(&path).unwrap(), before, "never repaired");
    // A damaged body too.
    let dir = crate::testing::private_root().unwrap();
    let path = dir.join(DEVICES_FILE);
    std::fs::write(&path, b"{ damaged").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let g = Fixture::in_dir(dir, true);
    assert!(g.svc.refused().is_some());
    assert_eq!(std::fs::read(&path).unwrap(), b"{ damaged");
}

#[test]
fn loading_drops_burned_ids_older_than_a_day() {
    let dir = crate::testing::private_root().unwrap();
    let mut r = Registry::default();
    r.burn([1; 16], T0 - BURNED_DAY - 1);
    r.burn([2; 16], T0 - 1000);
    r.save(&dir.join(DEVICES_FILE)).unwrap();
    let f = Fixture::in_dir(dir, true);
    let reg = f.svc.registry();
    assert!(!reg.is_burned(&[1; 16]));
    assert!(reg.is_burned(&[2; 16]));
}

const BURNED_DAY: u64 = crabitty_pairing::BURNED_KEEP_MS;

// ---------------------------------------------------- roles and listing

#[test]
fn roles_go_into_peer_info() {
    let f = Fixture::new();
    for (role, ceiling, admin) in [
        (DeviceRole::ReadOnly, Role::ReadOnly, false),
        (DeviceRole::ReadWrite, Role::ReadWrite, false),
        (DeviceRole::Admin, Role::ReadWrite, true),
    ] {
        let k = Identity::generate().unwrap();
        let p = add(&f, &k, role);
        assert_eq!(f.svc.lookup(&k.public()), Some((ceiling, admin)));
        assert_eq!(p.role_ceiling, ceiling);
        assert_eq!(p.admin, admin);
        assert_eq!(p.device.unwrap().key_id, k.key_id().hex());
    }
    // Unknown: unpaired.
    let k = Identity::generate().unwrap();
    assert_eq!(f.svc.lookup(&k.public()), None);
}

#[test]
fn an_expired_guest_is_unknown_and_revoked_at_the_next_check() {
    let f = Fixture::new();
    let k = Identity::generate().unwrap();
    let p = add(&f, &k, DeviceRole::ReadOnly);
    let fired = Arc::new(Mutex::new(Vec::new()));
    let ff = fired.clone();
    f.svc
        .on_revoke(Box::new(move |id| ff.lock().unwrap().push(id)));
    // `device.revoked` (15): the hook sees the removed entry and the cause.
    let gone = Arc::new(Mutex::new(Vec::new()));
    {
        let gone = gone.clone();
        f.svc.on_revoked(Arc::new(
            move |e: &crabitty_pairing::DeviceEntry, c: super::RevokeCause| {
                gone.lock().unwrap().push((e.key_id(), e.role, c));
            },
        ));
    }
    assert_eq!(
        f.ask(
            &local(),
            ControlMsg::DeviceSet {
                key_id: k.key_id().0,
                name: None,
                role: None,
                expires_ms: Some(Some(T0 + 1000)),
            }
        ),
        ControlMsg::Done
    );
    assert!(f.svc.lookup(&k.public()).is_some());
    f.advance(1000);
    assert_eq!(f.svc.lookup(&k.public()), None, "expired at the handshake");
    // Its requests in flight are refused too.
    assert!(matches!(
        f.ask(&p, ControlMsg::DevicesList),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    f.svc.tick();
    assert_eq!(*fired.lock().unwrap(), vec![k.key_id()]);
    assert_eq!(
        *gone.lock().unwrap(),
        vec![(
            k.key_id(),
            DeviceRole::ReadOnly,
            super::RevokeCause::Expired
        )]
    );
    assert_eq!(super::RevokeCause::Expired.word(), "expired");
    assert_eq!(super::RevokeCause::Revoked.word(), "admin");
    assert!(f.svc.registry().lookup(&k.key_id()).is_none());
    assert!(f.log.kinds().contains(&DeviceLogKind::Revoke));
}

#[test]
fn devices_list_shows_a_non_admin_its_own_entry_only() {
    let f = Fixture::new();
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    let admin = add(&f, &a, DeviceRole::Admin);
    let guest = add(&f, &b, DeviceRole::ReadOnly);
    let list = |p: &PeerInfo| match f.ask(p, ControlMsg::DevicesList) {
        ControlMsg::Devices { devices } => devices,
        other => panic!("{other:?}"),
    };
    let all = list(&admin);
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .any(|d| d.key_id == a.key_id().0 && d.this_device)
    );
    let own = list(&guest);
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].key_id, b.key_id().0);
    assert!(own[0].this_device);
    assert_eq!(list(&local()).len(), 2);
    // A Phase 5 non-admin peer (a bridge admitted another user) sees
    // nothing.
    let mut other = local();
    other.admin = false;
    assert!(list(&other).is_empty());
}

#[test]
fn admin_requests_need_an_admin_now() {
    let f = Fixture::new();
    let a = Identity::generate().unwrap();
    let mut p = add(&f, &a, DeviceRole::ReadWrite);
    // Even a peer that says admin is refused when its device is not.
    p.admin = true;
    assert!(matches!(
        f.invite(DeviceRole::ReadWrite),
        ControlMsg::Invitation { .. }
    ));
    let r = f.ask(
        &p,
        ControlMsg::InviteCreate {
            role: DeviceRole::Admin,
            ttl_s: 120,
            via: InviteVia {
                tls: true,
                broker: false,
            },
            join: false,
        },
    );
    assert!(matches!(
        r,
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // Lowering an admin closes its connections (the callback) and its
    // admin requests stop at once.
    let b = Identity::generate().unwrap();
    let pb = add(&f, &b, DeviceRole::Admin);
    let fired = Arc::new(Mutex::new(Vec::new()));
    let ff = fired.clone();
    f.svc
        .on_revoke(Box::new(move |id| ff.lock().unwrap().push(id)));
    assert_eq!(
        f.ask(
            &pb,
            ControlMsg::DeviceSet {
                key_id: b.key_id().0,
                name: Some("renamed".into()),
                role: Some(DeviceRole::ReadOnly),
                expires_ms: None,
            }
        ),
        ControlMsg::Done
    );
    assert_eq!(*fired.lock().unwrap(), vec![b.key_id()]);
    assert!(matches!(
        f.ask(
            &pb,
            ControlMsg::DeviceRevoke {
                key_id: a.key_id().0
            }
        ),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(f.log.kinds().contains(&DeviceLogKind::RoleChange));
    assert_eq!(
        f.svc.registry().lookup(&b.key_id()).unwrap().name,
        "renamed"
    );
}

// ------------------------------------------------------------ invitations

#[test]
fn invitations_are_bounded_and_their_uri_is_valid() {
    let f = Fixture::new();
    let m = f.invite(DeviceRole::ReadWrite);
    let ControlMsg::Invitation {
        inv_id,
        uri,
        endpoints,
        expires_ms,
        ..
    } = &m
    else {
        panic!("{m:?}")
    };
    assert_eq!(*expires_ms, T0 + 120_000);
    assert_eq!(endpoints, &vec!["100.64.0.7:7420".to_owned()]);
    assert!(uri.len() <= URI_BUILT_MAX);
    let u = PairUri::parse(uri).unwrap();
    assert_eq!(u.inv_id, *inv_id);
    assert_eq!(u.daemon_key_id, f.daemon_key().key_id());
    assert_eq!(u.role, DeviceRole::ReadWrite);
    for _ in 0..3 {
        assert!(matches!(
            f.invite(DeviceRole::ReadOnly),
            ControlMsg::Invitation { .. }
        ));
    }
    assert!(matches!(
        f.invite(DeviceRole::ReadOnly),
        ControlMsg::Error {
            code: ErrorCode::Limit,
            ..
        }
    ));
    // Expired ones make room.
    f.advance(120_001);
    assert!(matches!(
        f.invite(DeviceRole::ReadOnly),
        ControlMsg::Invitation { .. }
    ));
    for ttl in [0, 29, 601] {
        let r = f.ask(
            &local(),
            ControlMsg::InviteCreate {
                role: DeviceRole::ReadWrite,
                ttl_s: ttl,
                via: InviteVia {
                    tls: true,
                    broker: false,
                },
                join: false,
            },
        );
        assert!(
            matches!(
                r,
                ControlMsg::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "{ttl}"
        );
    }
}

#[test]
fn no_invitation_without_a_way_to_reach_the_daemon() {
    let f = Fixture::in_dir(crate::testing::private_root().unwrap(), false);
    assert!(matches!(
        f.invite(DeviceRole::ReadWrite),
        ControlMsg::Error {
            code: ErrorCode::Unsupported,
            ..
        }
    ));
}

#[test]
fn a_long_daemon_name_is_cut_and_the_broker_route_is_offered() {
    let dir = crate::testing::private_root().unwrap();
    let mut f = Fixture::in_dir(dir, true);
    let mut o = f.svc.inner.o.clone();
    o.daemon_name = "\u{e9}".repeat(200);
    f.svc = DeviceService::start(o);
    let broker = Arc::new(FakeBroker::new());
    f.svc.set_broker(broker.clone());
    let m = f.ask(
        &local(),
        ControlMsg::InviteCreate {
            role: DeviceRole::ReadWrite,
            ttl_s: 600,
            via: InviteVia {
                tls: true,
                broker: true,
            },
            join: true,
        },
    );
    let ControlMsg::Invitation {
        uri, broker: route, ..
    } = &m
    else {
        panic!("{m:?}")
    };
    assert!(uri.len() <= URI_BUILT_MAX);
    let u = PairUri::parse(uri).unwrap();
    assert_eq!(u.daemon_name.len(), 64);
    assert!(u.broker.is_some());
    assert_eq!(route.as_ref().unwrap().routing_id, [7; 16]);
}

#[test]
fn minted_ids_never_have_the_short_shape() {
    let f = Fixture::new();
    for _ in 0..50 {
        let (id, _) = invitation(&f.invite(DeviceRole::ReadWrite));
        assert!(!crabitty_pairing::is_short_inv_id(&id));
        assert_eq!(
            f.ask(&local(), ControlMsg::InviteCancel { inv_id: id }),
            ControlMsg::Done
        );
        assert!(f.svc.registry().is_burned(&id), "a cancel burns");
    }
}

// ------------------------------------------------------------- pairing

#[test]
fn pairing_with_the_full_form() {
    let f = Fixture::new();
    // `device.paired` (15; J3): the hook sees the saved entry once.
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let seen = Arc::clone(&seen);
        f.svc
            .on_paired(Arc::new(move |e: &crabitty_pairing::DeviceEntry| {
                seen.lock().unwrap().push(e.name.clone());
            }));
    }
    let inv = invitation(&f.invite(DeviceRole::ReadWrite));
    let dev = Identity::generate().unwrap();
    assert_eq!(f.svc.lookup(&dev.public()), None, "unpaired before");
    let x = FakeExporter::new();
    let (m, p) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &dev, &x), &x);
    let ControlMsg::Paired {
        role,
        daemon_name,
        notify_epoch,
        ticket,
    } = m
    else {
        panic!("{m:?}")
    };
    // A QR-paired device gets the offered role, read-write by default.
    assert_eq!(role, DeviceRole::ReadWrite);
    assert_eq!(daemon_name, "build box");
    assert_eq!(notify_epoch, 1);
    assert!(ticket.is_none(), "no broker registration");
    let p = p.unwrap();
    assert_eq!(p.kind, PeerKind::Tls);
    assert_eq!(p.role_ceiling, Role::ReadWrite);
    assert!(!p.admin);
    assert_eq!(p.bridge_addr.as_deref(), Some("100.64.0.9:50000"));
    assert_eq!(f.svc.lookup(&dev.public()), Some((Role::ReadWrite, false)));
    let reg = f.svc.registry();
    let e = reg.lookup(&dev.key_id()).unwrap();
    assert_eq!(e.name, "newphone", "sanitised");
    assert_eq!(e.added_by, "local");
    assert_eq!(e.install_id, [9; 16]);
    assert!(reg.is_burned(&inv.0));
    // K_notify epoch 1 from the connection's exporter (10.2).
    let k = f
        .store
        .get(
            &crate::relay::watch_key_service(),
            &notify_name(&dev.key_id(), 1),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        k,
        x.exporter("notify v1", Some(&1u32.to_be_bytes()))
            .unwrap()
            .to_vec()
    );
    // Single use: a second device with the same invitation is refused.
    let dev2 = Identity::generate().unwrap();
    let x2 = FakeExporter::new();
    let (m, p) = f
        .svc
        .pair(&dev2.public(), &unpaired(), full(inv, &dev2, &x2), &x2);
    assert!(refused(&m) && p.is_none());
    // A paired key is not unpaired any more.
    let inv2 = invitation(&f.invite(DeviceRole::ReadOnly));
    let (m, _) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv2, &dev, &x), &x);
    assert!(refused(&m));
    assert!(f.log.kinds().contains(&DeviceLogKind::Pair));
    assert_eq!(*seen.lock().unwrap(), vec!["newphone".to_owned()]);
}

#[test]
fn a_proof_is_bound_to_its_connection_and_key() {
    let f = Fixture::new();
    let inv = invitation(&f.invite(DeviceRole::ReadWrite));
    let dev = Identity::generate().unwrap();
    let other = Identity::generate().unwrap();
    let x = FakeExporter::new();
    // Made over another connection.
    let (m, _) = f.svc.pair(
        &dev.public(),
        &unpaired(),
        full(inv, &dev, &FakeExporter::new()),
        &x,
    );
    assert!(refused(&m));
    // Made for another key.
    let (m, _) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &other, &x), &x);
    assert!(refused(&m));
    // Wrong secret.
    let (m, _) = f.svc.pair(
        &dev.public(),
        &unpaired(),
        full((inv.0, [1; 32]), &dev, &x),
        &x,
    );
    assert!(refused(&m));
    // Unknown invitation id: the same answer.
    let (m, _) = f.svc.pair(
        &dev.public(),
        &unpaired(),
        full(([5; 16], inv.1), &dev, &x),
        &x,
    );
    assert!(refused(&m));
    // Still open after 3 failures: the right proof pairs.
    let (m, _) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &dev, &x), &x);
    assert!(matches!(m, ControlMsg::Paired { .. }), "{m:?}");
    // Not over a local or SSH connection, and not through `answer`.
    let inv = invitation(&f.invite(DeviceRole::ReadWrite));
    let d3 = Identity::generate().unwrap();
    let (m, _) = f.svc.pair(&d3.public(), &local(), full(inv, &d3, &x), &x);
    assert!(refused(&m));
    assert!(refused(&f.ask(&unpaired(), full(inv, &d3, &x))));
}

#[test]
fn five_failures_burn_the_invitation() {
    let f = Fixture::new();
    let inv = invitation(&f.invite(DeviceRole::ReadWrite));
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    for _ in 0..FAILURES_MAX {
        let (m, _) = f.svc.pair(
            &dev.public(),
            &unpaired(),
            full((inv.0, [0; 32]), &dev, &x),
            &x,
        );
        assert!(refused(&m));
    }
    assert!(f.svc.registry().is_burned(&inv.0));
    let (m, _) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &dev, &x), &x);
    assert!(refused(&m), "burned after the fifth failure");
    // Summarised in the access log after 10 minutes, without secrets.
    f.advance(SUMMARY_EVERY_MS);
    f.svc.tick();
    assert!(f.log.kinds().contains(&DeviceLogKind::AuthFailureSummary));
    let text = f.log.all_text();
    let hex: String = inv.1.iter().map(|b| format!("{b:02x}")).collect();
    assert!(!text.contains(&hex) && !text.contains(&format!("{:?}", inv.1)));
}

#[test]
fn an_expired_invitation_is_refused() {
    let f = Fixture::new();
    let inv = invitation(&f.invite(DeviceRole::ReadWrite));
    f.advance(120_000);
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let (m, _) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &dev, &x), &x);
    assert!(refused(&m));
}

#[test]
fn pairing_with_the_short_form() {
    let f = Fixture::new();
    let inv = invitation(&f.invite(DeviceRole::ReadOnly));
    let (prefix, s16) = short_form(&inv.0, &inv.1);
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let e = x.exporter("pair v1", None).unwrap();
    // The full-form proof does not verify as a short one.
    let wrong = pair_req(
        short_inv_id(prefix),
        pair_proof(&inv.1, &inv.0, &dev.public(), &e),
    );
    let (m, _) = f.svc.pair(&dev.public(), &unpaired(), wrong, &x);
    assert!(refused(&m));
    let req = pair_req(
        short_inv_id(prefix),
        pair_proof_short(&s16, prefix, &dev.public(), &e),
    );
    let (m, p) = f.svc.pair(&dev.public(), &unpaired(), req, &x);
    assert!(
        matches!(
            m,
            ControlMsg::Paired {
                role: DeviceRole::ReadOnly,
                ..
            }
        ),
        "{m:?}"
    );
    assert_eq!(p.unwrap().role_ceiling, Role::ReadOnly);
    assert!(f.svc.registry().is_burned(&inv.0));
}

#[test]
fn a_short_form_failure_counts_against_every_invitation_its_prefix_matched() {
    let f = Fixture::new();
    // Two open invitations sharing a prefix (injected: minting one by
    // chance takes 2^32 tries), and one that does not.
    let mut a = [0x11; 16];
    let mut b = [0x22; 16];
    b[..4].copy_from_slice(&a[..4]);
    a[15] = 1;
    let c = [0x33; 16];
    {
        let mut st = f.svc.state();
        for id in [a, b, c] {
            st.invites.push(Invite {
                id,
                secret: Zeroizing::new([0x44; 32]),
                role: DeviceRole::ReadWrite,
                expires_ms: T0 + 60_000,
                failures: 0,
                join: false,
                by: "local".into(),
            });
        }
    }
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let mut prefix = [0u8; 4];
    prefix.copy_from_slice(&a[..4]);
    for _ in 0..FAILURES_MAX {
        let (m, _) = f.svc.pair(
            &dev.public(),
            &unpaired(),
            pair_req(short_inv_id(prefix), [0; 32]),
            &x,
        );
        assert!(refused(&m));
    }
    let reg = f.svc.registry();
    assert!(reg.is_burned(&a) && reg.is_burned(&b));
    assert!(!reg.is_burned(&c));
    let st = f.svc.state();
    assert_eq!(st.invites.len(), 1);
    assert_eq!(st.invites[0].failures, 0);
}

#[test]
fn pairing_over_the_broker_carries_a_ticket_and_revocation_denies_it() {
    let f = Fixture::new();
    let broker = Arc::new(FakeBroker::new());
    f.svc.set_broker(broker.clone());
    let inv = invitation(&f.invite(DeviceRole::ReadWrite));
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let mut peer = unpaired();
    peer.kind = PeerKind::Broker;
    peer.bridge_addr = None;
    let (m, p) = f.svc.pair(&dev.public(), &peer, full(inv, &dev, &x), &x);
    let ControlMsg::Paired {
        ticket: Some(t), ..
    } = m
    else {
        panic!("{m:?}")
    };
    let t = Ticket::from_bytes(&t).unwrap();
    assert!(t.verify(&broker.key.public()));
    assert_eq!(p.unwrap().kind, PeerKind::Broker);
    assert!(!f.svc.ticket_denied(&t.ticket_id));
    let fired = Arc::new(Mutex::new(Vec::new()));
    let ff = fired.clone();
    f.svc
        .on_revoke(Box::new(move |id| ff.lock().unwrap().push(id)));
    let gone = Arc::new(Mutex::new(Vec::new()));
    {
        let gone = gone.clone();
        f.svc.on_revoked(Arc::new(
            move |e: &crabitty_pairing::DeviceEntry, c: super::RevokeCause| {
                gone.lock().unwrap().push((e.key_id(), c));
            },
        ));
    }
    assert_eq!(
        f.ask(
            &local(),
            ControlMsg::DeviceRevoke {
                key_id: dev.key_id().0
            }
        ),
        ControlMsg::Done
    );
    assert_eq!(*fired.lock().unwrap(), vec![dev.key_id()]);
    assert_eq!(
        *gone.lock().unwrap(),
        vec![(dev.key_id(), super::RevokeCause::Revoked)]
    );
    assert!(f.svc.ticket_denied(&t.ticket_id));
    assert_eq!(*broker.denied.lock().unwrap(), vec![t.ticket_id]);
    assert_eq!(f.svc.denied_tickets(), vec![(t.ticket_id, t.exp_ms)]);
    // Its K_notify is purged and it is unknown.
    assert!(
        f.store
            .get(
                &crate::relay::watch_key_service(),
                &notify_name(&dev.key_id(), 1)
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(f.svc.lookup(&dev.public()), None);
    assert!(f.log.kinds().contains(&DeviceLogKind::Revoke));
    // Revoking again: not found.
    assert!(matches!(
        f.ask(
            &local(),
            ControlMsg::DeviceRevoke {
                key_id: dev.key_id().0
            }
        ),
        ControlMsg::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

// ------------------------------------------------------------ join wraps

#[test]
fn a_join_wrap_goes_once_to_the_device_on_its_pairing_connection() {
    let f = Fixture::new();
    let m = f.ask(
        &local(),
        ControlMsg::InviteCreate {
            role: DeviceRole::ReadWrite,
            ttl_s: 120,
            via: InviteVia {
                tls: true,
                broker: false,
            },
            join: true,
        },
    );
    let inv = invitation(&m);
    let wrap = vec![0xab; crabitty_pairing::JOIN_WRAP_LEN];
    assert_eq!(
        f.ask(
            &local(),
            ControlMsg::JoinDeposit {
                inv_id: inv.0,
                wrap: wrap.clone()
            }
        ),
        ControlMsg::Done
    );
    assert!(matches!(
        f.ask(
            &local(),
            ControlMsg::JoinDeposit {
                inv_id: inv.0,
                wrap: wrap.clone()
            }
        ),
        ControlMsg::Error {
            code: ErrorCode::Exists,
            ..
        }
    ));
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let (_, p) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &dev, &x), &x);
    let p = p.unwrap();
    // Another connection of the same device: nothing.
    let other = FakeExporter::new();
    let fetch = || ControlMsg::JoinFetch { inv_id: inv.0 };
    assert!(matches!(
        f.svc.answer(&p, ConnId(2), fetch(), Some(&other)),
        ControlMsg::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    assert_eq!(
        f.svc.answer(&p, ConnId(2), fetch(), Some(&x)),
        ControlMsg::JoinWrap { wrap }
    );
    assert!(matches!(
        f.svc.answer(&p, ConnId(2), fetch(), Some(&x)),
        ControlMsg::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    // No deposit for an invitation minted without `join`.
    let inv2 = invitation(&f.invite(DeviceRole::ReadWrite));
    assert!(matches!(
        f.ask(
            &local(),
            ControlMsg::JoinDeposit {
                inv_id: inv2.0,
                wrap: vec![1; 81]
            }
        ),
        ControlMsg::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

/// 7.5, 11.3 (J3): with the sync key on this machine, an invitation with
/// `join` carries `&j=` and its wrap is already deposited; the device
/// fetches exactly that wrap on its pairing connection.
#[test]
fn an_invitation_with_join_carries_j_and_the_local_sync_keys_wrap() {
    struct Src(std::sync::Mutex<Vec<[u8; 16]>>);
    impl crate::devices::JoinSource for Src {
        fn join_material(
            &self,
            inv_id: &[u8; 16],
        ) -> Result<(crabitty_crypto::zeroize::Zeroizing<[u8; 32]>, Vec<u8>), String> {
            self.0.lock().unwrap().push(*inv_id);
            Ok((
                crabitty_crypto::zeroize::Zeroizing::new([7; 32]),
                vec![0xcd; crabitty_pairing::JOIN_WRAP_LEN],
            ))
        }
    }
    let f = Fixture::new();
    let src = Arc::new(Src(std::sync::Mutex::new(Vec::new())));
    f.svc.set_join_source(src.clone());
    let m = f.ask(
        &local(),
        ControlMsg::InviteCreate {
            role: DeviceRole::ReadWrite,
            ttl_s: 120,
            via: InviteVia {
                tls: true,
                broker: false,
            },
            join: true,
        },
    );
    let ControlMsg::Invitation { uri, .. } = &m else {
        panic!("{m:?}")
    };
    let parsed = crabitty_pairing::PairUri::parse(uri).unwrap();
    assert_eq!(
        parsed.join.as_ref().map(|j| j.as_bytes().to_vec()),
        Some(vec![7; 32])
    );
    let inv = invitation(&m);
    assert_eq!(
        *src.0.lock().unwrap(),
        vec![inv.0],
        "bound to the invitation"
    );
    // Already deposited: a second deposit is refused.
    assert!(matches!(
        f.ask(
            &local(),
            ControlMsg::JoinDeposit {
                inv_id: inv.0,
                wrap: vec![1; 81]
            }
        ),
        ControlMsg::Error {
            code: ErrorCode::Exists,
            ..
        }
    ));
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let (_, p) = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &dev, &x), &x);
    assert_eq!(
        f.svc.answer(
            &p.unwrap(),
            ConnId(2),
            ControlMsg::JoinFetch { inv_id: inv.0 },
            Some(&x)
        ),
        ControlMsg::JoinWrap {
            wrap: vec![0xcd; crabitty_pairing::JOIN_WRAP_LEN]
        }
    );
    // Without `join`, no material is asked for and the URI has no `j`.
    let m = f.invite(DeviceRole::ReadOnly);
    let ControlMsg::Invitation { uri, .. } = &m else {
        panic!("{m:?}")
    };
    assert!(
        crabitty_pairing::PairUri::parse(uri)
            .unwrap()
            .join
            .is_none()
    );
    assert_eq!(src.0.lock().unwrap().len(), 1);
}

// ----------------------------------------------------------- SSH bootstrap

fn enroll(f: &Fixture, peer: &PeerInfo, conn: ConnId, dev: &Identity) -> ControlMsg {
    let ControlMsg::Nonce { nonce } = f.svc.answer(peer, conn, ControlMsg::EnrollNonce, None)
    else {
        panic!("no nonce")
    };
    let m = crabitty_pairing::enroll_ssh_message(&nonce, &f.daemon_key().key_id(), &dev.public());
    f.svc.answer(
        peer,
        conn,
        ControlMsg::EnrollOverSsh {
            public: dev.public().sec1().to_vec(),
            name: "laptop".into(),
            platform: Platform::Linux,
            install_id: [5; 16],
            sig: dev.sign(&m).to_vec(),
        },
        None,
    )
}

#[test]
fn the_ssh_bootstrap_registers_an_admin() {
    let f = Fixture::new();
    let dev = Identity::generate().unwrap();
    let m = enroll(&f, &ssh(), ConnId(4), &dev);
    assert_eq!(
        m,
        ControlMsg::Paired {
            role: DeviceRole::Admin,
            daemon_name: "build box".into(),
            notify_epoch: 0,
            ticket: None,
        }
    );
    let reg = f.svc.registry();
    let e = reg.lookup(&dev.key_id()).unwrap();
    assert_eq!(e.added_by, "ssh");
    assert_eq!(e.notify_epoch, 0);
    assert_eq!(f.svc.lookup(&dev.public()), Some((Role::ReadWrite, true)));
    // Over a local connection too, recorded as such.
    let d2 = Identity::generate().unwrap();
    assert!(matches!(
        enroll(&f, &local(), ConnId(5), &d2),
        ControlMsg::Paired { .. }
    ));
    assert_eq!(
        f.svc.registry().lookup(&d2.key_id()).unwrap().added_by,
        "local"
    );
}

#[test]
fn the_ssh_bootstrap_refuses_network_peers_reuse_and_bad_signatures() {
    let f = Fixture::new();
    let a = Identity::generate().unwrap();
    // A network peer, even an admin device, asking directly (the actor
    // refuses it first; this does not rely on it).
    let mut tls = add(&f, &a, DeviceRole::Admin);
    tls.admin = true;
    assert!(matches!(
        f.svc.answer(&tls, ConnId(1), ControlMsg::EnrollNonce, None),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    let dev = Identity::generate().unwrap();
    let ControlMsg::Nonce { nonce } =
        f.svc
            .answer(&ssh(), ConnId(7), ControlMsg::EnrollNonce, None)
    else {
        panic!()
    };
    let msg = crabitty_pairing::enroll_ssh_message(&nonce, &f.daemon_key().key_id(), &dev.public());
    let req = |sig: Vec<u8>| ControlMsg::EnrollOverSsh {
        public: dev.public().sec1().to_vec(),
        name: "laptop".into(),
        platform: Platform::Linux,
        install_id: [5; 16],
        sig,
    };
    // On a network connection: refused.
    assert!(matches!(
        f.svc
            .answer(&tls, ConnId(7), req(dev.sign(&msg).to_vec()), None),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // On another connection: no nonce there.
    assert!(matches!(
        f.svc
            .answer(&ssh(), ConnId(8), req(dev.sign(&msg).to_vec()), None),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // A wrong signature uses the nonce up.
    let other = Identity::generate().unwrap();
    assert!(matches!(
        f.svc
            .answer(&ssh(), ConnId(7), req(other.sign(&msg).to_vec()), None),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        f.svc
            .answer(&ssh(), ConnId(7), req(dev.sign(&msg).to_vec()), None),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // An expired nonce.
    let ControlMsg::Nonce { nonce } =
        f.svc
            .answer(&ssh(), ConnId(9), ControlMsg::EnrollNonce, None)
    else {
        panic!()
    };
    f.advance(NONCE_TTL_MS);
    let msg = crabitty_pairing::enroll_ssh_message(&nonce, &f.daemon_key().key_id(), &dev.public());
    assert!(matches!(
        f.svc
            .answer(&ssh(), ConnId(9), req(dev.sign(&msg).to_vec()), None),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(f.svc.registry().lookup(&dev.key_id()).is_none());
}

#[test]
fn device_proof_signs_only_the_enrolment_layout_for_a_local_admin() {
    let dir = crate::testing::private_root().unwrap();
    let mut f = Fixture::in_dir(dir, true);
    let device = Arc::new(Identity::generate().unwrap());
    let mut o = f.svc.inner.o.clone();
    o.device_key = Some(device.clone());
    f.svc = DeviceService::start(o);
    let nonce = [6; 32];
    let daemon = KeyId([8; 16]);
    let m = f.ask(
        &local(),
        ControlMsg::DeviceProof {
            purpose: ProofPurpose::EnrollSsh {
                nonce,
                daemon_key_id: daemon.0,
            },
        },
    );
    let ControlMsg::Proof { device_key, sig } = m else {
        panic!("{m:?}")
    };
    assert_eq!(device_key, device.public().sec1().to_vec());
    assert!(crabitty_pairing::enroll_ssh_verify(
        &nonce,
        &daemon,
        &device.public(),
        &sig
    ));
    assert!(matches!(
        f.ask(
            &ssh(),
            ControlMsg::DeviceProof {
                purpose: ProofPurpose::EnrollSsh {
                    nonce,
                    daemon_key_id: daemon.0
                }
            }
        ),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
}

// --------------------------------------------------------------- rotations

#[test]
fn a_device_rotates_its_key_on_its_own_connection() {
    let f = Fixture::new();
    let old = Identity::generate().unwrap();
    let peer = add(&f, &old, DeviceRole::ReadWrite);
    // A K_notify to carry over (a `DeviceAdd` entry is at epoch 0).
    f.store
        .put(
            &crate::relay::watch_key_service(),
            &notify_name(&old.key_id(), 0),
            &[1; 32],
        )
        .unwrap();
    let new = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let rx = x.exporter("rotate v1", None).unwrap();
    let daemon = f.daemon_key().key_id();
    let good = crabitty_pairing::rotate_device_message(&daemon, &old.key_id(), &new.public(), &rx);
    let req = |sig: Vec<u8>| ControlMsg::RotateDeviceKey {
        new_public: new.public().sec1().to_vec(),
        sig_new: sig,
    };
    // Signed over another connection's exporter, or by the old key.
    let other = FakeExporter::new().exporter("rotate v1", None).unwrap();
    let bad =
        crabitty_pairing::rotate_device_message(&daemon, &old.key_id(), &new.public(), &other);
    assert!(matches!(
        f.svc
            .answer(&peer, ConnId(1), req(new.sign(&bad).to_vec()), Some(&x)),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        f.svc
            .answer(&peer, ConnId(1), req(old.sign(&good).to_vec()), Some(&x)),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // Without TLS (a local peer cannot rotate a device key).
    assert!(matches!(
        f.svc
            .answer(&local(), ConnId(1), req(new.sign(&good).to_vec()), None),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert_eq!(
        f.svc
            .answer(&peer, ConnId(1), req(new.sign(&good).to_vec()), Some(&x)),
        ControlMsg::Done
    );
    let reg = f.svc.registry();
    assert!(reg.lookup(&old.key_id()).is_none());
    let e = reg.lookup(&new.key_id()).unwrap();
    assert_eq!(e.role, DeviceRole::ReadWrite);
    assert_eq!(e.name, "phone");
    assert_eq!(f.svc.lookup(&new.public()), Some((Role::ReadWrite, false)));
    assert_eq!(f.svc.lookup(&old.public()), None);
    let svc = crate::relay::watch_key_service();
    assert_eq!(
        f.store.get(&svc, &notify_name(&new.key_id(), 0)).unwrap(),
        Some(vec![1; 32])
    );
    assert!(
        f.store
            .get(&svc, &notify_name(&old.key_id(), 0))
            .unwrap()
            .is_none()
    );
    assert!(f.log.kinds().contains(&DeviceLogKind::DeviceKeyRotate));
}

#[test]
fn the_daemon_key_rotates_after_every_device_acknowledged() {
    let f = Fixture::new();
    let old = f.daemon_key();
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    let pa = add(&f, &a, DeviceRole::ReadWrite);
    let pb = add(&f, &b, DeviceRole::ReadOnly);
    assert!(f.svc.daemon_rotation_message().is_none());
    let next_id = f.svc.rotate_daemon_begin().unwrap();
    assert_eq!(
        f.svc.registry().daemon_rotation.unwrap().next_key_id,
        next_id
    );
    let Some(ControlMsg::DaemonRotation {
        next_public,
        sig_old,
        sig_next,
    }) = f.svc.daemon_rotation_message()
    else {
        panic!("no announcement")
    };
    let next = crabitty_crypto::PublicKey::from_sec1(&next_public).unwrap();
    assert_eq!(next.key_id(), next_id);
    // Both signatures are checked: either one wrong fails.
    assert!(crabitty_pairing::daemon_rotation_verify(
        &old.public(),
        &next,
        &sig_old,
        &sig_next
    ));
    let mut bad = sig_old.clone();
    bad[10] ^= 1;
    assert!(!crabitty_pairing::daemon_rotation_verify(
        &old.public(),
        &next,
        &bad,
        &sig_next
    ));
    assert!(!crabitty_pairing::daemon_rotation_verify(
        &old.public(),
        &next,
        &sig_old,
        &sig_old
    ));
    assert!(!f.svc.daemon_rotation_due());
    assert!(matches!(
        f.ask(
            &pa,
            ControlMsg::RotationAck {
                next_key_id: [0; 16]
            }
        ),
        ControlMsg::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    assert_eq!(
        f.ask(
            &pa,
            ControlMsg::RotationAck {
                next_key_id: next_id.0
            }
        ),
        ControlMsg::Done
    );
    assert!(!f.svc.daemon_rotation_due());
    assert_eq!(
        f.ask(
            &pb,
            ControlMsg::RotationAck {
                next_key_id: next_id.0
            }
        ),
        ControlMsg::Done
    );
    assert!(f.svc.daemon_rotation_due());
    let switched = Arc::new(AtomicU64::new(0));
    let s = switched.clone();
    f.svc.on_daemon_switch(Arc::new(move || {
        s.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(f.svc.rotate_daemon_switch().unwrap(), next_id);
    assert_eq!(switched.load(Ordering::SeqCst), 1);
    assert!(f.svc.registry().daemon_rotation.is_none());
    let stored = f
        .store
        .get(
            crate::access_log::identity_service(),
            crate::access_log::IDENTITY_NAME,
        )
        .unwrap()
        .unwrap();
    assert_eq!(Identity::from_pkcs8(&stored).unwrap().key_id(), next_id);
    let kinds = f.log.kinds();
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == DeviceLogKind::DaemonKeyRotate)
            .count(),
        2
    );
}

#[test]
fn the_daemon_key_rotation_switches_after_thirty_days_anyway() {
    let f = Fixture::new();
    let a = Identity::generate().unwrap();
    add(&f, &a, DeviceRole::ReadWrite);
    f.svc.rotate_daemon_begin().unwrap();
    assert!(!f.svc.daemon_rotation_due());
    f.advance(ROTATION_WINDOW_MS);
    assert!(f.svc.daemon_rotation_due());
}

// ------------------------------------------------- daemon info, identity

#[test]
fn daemon_info_shows_admin_fields_to_admins_only() {
    let f = Fixture::new();
    let key = f.daemon_key();
    let a = Identity::generate().unwrap();
    let guest = add(&f, &a, DeviceRole::ReadOnly);
    let ControlMsg::DaemonInfoReply {
        app_version,
        daemon_key_id,
        install_id,
        listen,
        broker,
        counters,
    } = f.ask(&local(), ControlMsg::DaemonInfo)
    else {
        panic!()
    };
    assert_eq!(app_version, "1.2.3");
    assert_eq!(daemon_key_id, Some(key.key_id().0));
    assert_ne!(install_id, [0; 16]);
    assert_eq!(listen.as_deref(), Some("100.64.0.7:7420"));
    assert_eq!(broker, Some(BrokerState::Off));
    assert_eq!(counters.unwrap().rate_limited, 3);
    // With a broker link, its counters add to the listener's (6.3; J3).
    f.svc.set_broker(Arc::new(FakeBroker::new()));
    let ControlMsg::DaemonInfoReply { counters, .. } = f.ask(&local(), ControlMsg::DaemonInfo)
    else {
        panic!()
    };
    let c = counters.unwrap();
    assert_eq!(
        (c.rate_limited, c.unpaired_closed),
        (33, 44),
        "listener plus broker"
    );
    let ControlMsg::DaemonInfoReply {
        install_id: again,
        listen,
        broker,
        counters,
        daemon_key_id,
        ..
    } = f.ask(&guest, ControlMsg::DaemonInfo)
    else {
        panic!()
    };
    assert_eq!(again, install_id, "one install id");
    assert_eq!(daemon_key_id, Some(key.key_id().0));
    assert!(listen.is_none() && broker.is_none() && counters.is_none());
}

#[test]
fn identity_request_names_either_key() {
    let f = Fixture::new();
    let ControlMsg::IdentityKey { key_id, public } = f.ask(
        &local(),
        ControlMsg::IdentityRequest2 {
            which: IdentityWhich::Daemon,
        },
    ) else {
        panic!()
    };
    assert_eq!(key_id, f.daemon_key().key_id().0);
    assert_eq!(public, f.daemon_key().public().sec1().to_vec());
    let ControlMsg::IdentityKey { key_id: dev_id, .. } = f.ask(
        &local(),
        ControlMsg::IdentityRequest2 {
            which: IdentityWhich::Device,
        },
    ) else {
        panic!()
    };
    assert_ne!(dev_id, key_id, "never one identity (4.1)");
    // The device identity is the stored one, stable.
    let ControlMsg::IdentityKey { key_id: d2, .. } = f.ask(
        &local(),
        ControlMsg::IdentityRequest2 {
            which: IdentityWhich::Device,
        },
    ) else {
        panic!()
    };
    assert_eq!(d2, dev_id);
    assert!(
        f.store
            .get(crate::access_log::identity_service(), DEVICE_IDENTITY_NAME)
            .unwrap()
            .is_some()
    );
}

#[test]
fn records_and_debug_carry_no_secret() {
    let f = Fixture::new();
    let m = f.invite(DeviceRole::ReadWrite);
    let inv = invitation(&m);
    let dev = Identity::generate().unwrap();
    let x = FakeExporter::new();
    let _ = f
        .svc
        .pair(&dev.public(), &unpaired(), full(inv, &dev, &x), &x);
    let secret_hex: String = inv.1.iter().map(|b| format!("{b:02x}")).collect();
    for text in [f.log.all_text(), format!("{:?}", f.svc)] {
        assert!(!text.contains(&secret_hex));
        assert!(!text.contains(&format!("{:?}", inv.1)));
    }
    let kinds = f.log.kinds();
    assert_eq!(kinds, vec![DeviceLogKind::Pair]);
    // The Persist adapter writes each kind as its own action.
    let r = access_record(&f.log.0.lock().unwrap()[0]);
    assert_eq!(r.action, crate::msg::AccessAction::Pair);
    assert_eq!(r.transport, PeerKind::Tls);
    for k in [
        DeviceLogKind::Pair,
        DeviceLogKind::Revoke,
        DeviceLogKind::RoleChange,
        DeviceLogKind::DeviceKeyRotate,
        DeviceLogKind::DaemonKeyRotate,
        DeviceLogKind::BindChange,
        DeviceLogKind::GrantDeposit,
        DeviceLogKind::AuthFailureSummary,
    ] {
        assert!(!k.as_str().is_empty());
    }
}

// ------------------------------------- writers for the service agent

#[test]
fn the_service_agent_records_push_targets_and_epochs_through_the_registry() {
    let f = Fixture::new();
    let k = Identity::generate().unwrap();
    add(&f, &k, DeviceRole::ReadOnly);
    let id = k.key_id();
    let push = crabitty_pairing::PushEntry {
        push_id: [4; 16],
        relay_url: "https://relay.example".into(),
        enabled: true,
    };
    f.svc.set_push(&id, Some(push.clone())).unwrap();
    assert_eq!(f.svc.registry().lookup(&id).unwrap().push, Some(push));
    // A credential in the URL is refused and nothing changes.
    let bad = crabitty_pairing::PushEntry {
        push_id: [5; 16],
        relay_url: "https://key@relay.example".into(),
        enabled: true,
    };
    assert!(f.svc.set_push(&id, Some(bad)).is_err());
    assert_eq!(
        f.svc
            .registry()
            .lookup(&id)
            .unwrap()
            .push
            .clone()
            .unwrap()
            .push_id,
        [4; 16]
    );
    f.svc.set_push(&id, None).unwrap();
    assert!(f.svc.registry().lookup(&id).unwrap().push.is_none());
    assert!(f.svc.set_push(&KeyId([0; 16]), None).is_err());
    // Epochs only move forward, with their start time.
    f.advance(5);
    f.svc.set_notify_epoch(&id, 1).unwrap();
    let e = f.svc.registry().lookup(&id).unwrap().clone();
    assert_eq!((e.notify_epoch, e.epoch_started_ms), (1, T0 + 5));
    assert!(f.svc.set_notify_epoch(&id, 1).is_err());
    let on_disk = Registry::load(&f.dir.join(DEVICES_FILE)).unwrap();
    assert_eq!(on_disk.lookup(&id).unwrap().notify_epoch, 1);
}

// ------------------------------------------------- over a real handshake

/// The unpaired path and both proof forms over the 5.1 handshake
/// (loopback TCP, the session-tls crate): the daemon end passes its
/// transport's exporter handle as `ConnInfo.exporter` would carry it.
#[test]
fn pairing_over_a_real_tls_handshake() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    use crabitty_session_tls::{
        ConnPolicy, Duplex, PinnedKeys, TlsTransport, client_config, server_config,
    };

    let f = Fixture::new();
    let daemon = f.daemon_key();
    for short in [false, true] {
        let inv = invitation(&f.invite(DeviceRole::ReadWrite));
        let device = Arc::new(Identity::generate().unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let scfg = server_config(daemon.clone()).unwrap();
        let svc = f.svc.clone();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let acc = TlsTransport::accept_with(
                Duplex::tcp(sock).unwrap(),
                scfg,
                PeerKind::Tls,
                Instant::now() + Duration::from_secs(10),
                ConnPolicy::default(),
            )
            .unwrap();
            // Unpaired: the handshake succeeded and the key is unknown.
            assert_eq!(svc.lookup(&acc.client_key), None);
            let x = TlsExporter(acc.transport.exporter_handle());
            let mut t = acc.transport;
            let mut b = [0u8; 48];
            t.read_exact(&mut b).unwrap();
            let mut inv_id = [0u8; 16];
            inv_id.copy_from_slice(&b[..16]);
            let mut proof = [0u8; 32];
            proof.copy_from_slice(&b[16..]);
            let (m, p) = svc.pair(&acc.client_key, &unpaired(), pair_req(inv_id, proof), &x);
            (m, p, acc.client_key)
        });
        let ccfg = client_config(device.clone(), PinnedKeys::One(daemon.public())).unwrap();
        let mut client = TlsTransport::connect_with(
            Duplex::tcp(TcpStream::connect(addr).unwrap()).unwrap(),
            ccfg,
            PeerKind::Tls,
            Instant::now() + Duration::from_secs(10),
            ConnPolicy::default(),
        )
        .unwrap();
        let e = client.exporter("pair v1", None).unwrap();
        let (id, proof) = if short {
            let (prefix, s16) = short_form(&inv.0, &inv.1);
            (
                short_inv_id(prefix),
                pair_proof_short(&s16, prefix, &device.public(), &e),
            )
        } else {
            (inv.0, pair_proof(&inv.1, &inv.0, &device.public(), &e))
        };
        let mut b = id.to_vec();
        b.extend_from_slice(&proof);
        client.write_all(&b).unwrap();
        client.flush().unwrap();
        let (m, p, seen) = server.join().unwrap();
        assert!(matches!(m, ControlMsg::Paired { .. }), "{m:?}");
        assert_eq!(seen, device.public());
        assert_eq!(p.unwrap().role_ceiling, Role::ReadWrite);
        assert_eq!(
            f.svc.lookup(&device.public()),
            Some((Role::ReadWrite, false))
        );
    }
}
