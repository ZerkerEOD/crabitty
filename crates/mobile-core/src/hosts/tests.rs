//! Tests of every exported `hosts` function with the fakes of
//! `crate::testing` and a fake device agent, and of the file discipline.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeyId, PublicKey};
use crabitty_device_agent::{AgentError, JoinMaterial, PairOutcome, RoutePref as AgentPref};
use crabitty_pairing::{JoinUri, KnownDaemon, KnownDaemons, PairUri, Role, Secret};

use super::agent::AgentOps;
use super::*;
use crate::api::ctx::{Ctx, Signal};
use crate::api::{
    CoreError, DeviceRole, HostAlert, KeyRowItem, LastView, MobileCore, Osc52Policy, PairInputKind,
    PlatformError, PlatformKeyStore, PlatformSigner, RoutePref, ThemeSource,
};
use crate::testing::{
    CoreEvent, ManualClock, MemoryKeyStore, RecordingCoreEvents, SoftwareSigner, TestTrust, config,
};

const T0: u64 = 1_800_000_000_000;
const WAIT: Duration = Duration::from_secs(10);
const H: u64 = 60 * 60 * 1000;

// ------------------------------------------------------------------ fakes

/// A signer that counts key creations.
#[derive(Default)]
struct CountingSigner {
    inner: SoftwareSigner,
    ensures: AtomicU64,
}

impl PlatformSigner for CountingSigner {
    fn ensure_key(&self, alias: String) -> Result<Vec<u8>, PlatformError> {
        self.ensures.fetch_add(1, Ordering::SeqCst);
        self.inner.ensure_key(alias)
    }
    fn sign(&self, alias: String, message: Vec<u8>) -> Result<Vec<u8>, PlatformError> {
        self.inner.sign(alias, message)
    }
    fn delete_key(&self, alias: String) -> Result<(), PlatformError> {
        self.inner.delete_key(alias)
    }
    fn hardware_level(&self, alias: String) -> crate::api::HardwareLevel {
        self.inner.hardware_level(alias)
    }
}

/// A device agent in memory.
#[derive(Default)]
struct FakeAgent {
    known: Mutex<KnownDaemons>,
    /// Daemon keys the fake can pair with (by key id).
    keys: Mutex<Vec<PublicKey>>,
    /// The key the short-code check shows.
    check_key: Mutex<Option<PublicKey>>,
    pair_error: Mutex<Option<AgentError>>,
    leave_error: Mutex<Option<AgentError>>,
    renew_result: Mutex<Option<Result<bool, AgentError>>>,
    with_join: Mutex<bool>,
    tickets: Mutex<BTreeMap<[u8; 16], u64>>,
    calls: Mutex<Vec<String>>,
}

impl FakeAgent {
    fn call(&self, s: String) {
        self.calls.lock().unwrap().push(s);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn add_key(&self) -> PublicKey {
        let k = Identity::generate().unwrap().public();
        self.keys.lock().unwrap().push(k.clone());
        k
    }

    /// A paired daemon put straight into the list.
    fn add_known(&self, name: &str, endpoints: &[&str], broker: bool) -> KnownDaemon {
        let mut d = KnownDaemon::new(self.add_key(), name.to_owned(), Role::ReadWrite);
        d.endpoints = endpoints.iter().map(|e| (*e).to_owned()).collect();
        if broker {
            d.broker = Some(("https://broker.example.org".to_owned(), [7; 16]));
        }
        self.known.lock().unwrap().daemons.push(d.clone());
        d
    }

    fn paired(
        &self,
        key: PublicKey,
        name: &str,
        endpoints: Vec<String>,
        role: Role,
    ) -> PairOutcome {
        let mut d = KnownDaemon::new(key, name.to_owned(), role);
        d.endpoints = endpoints;
        let mut k = self.known.lock().unwrap();
        k.daemons.retain(|o| o.key != d.key);
        k.daemons.push(d.clone());
        let join = (*self.with_join.lock().unwrap()).then(|| JoinMaterial {
            j: Secret::new(&[9; 32]),
            inv_id: [1; 16],
            wrap: crabitty_session_client::SecretBytes(vec![0; 8]),
        });
        PairOutcome {
            daemon: d,
            role,
            join,
        }
    }
}

impl AgentOps for FakeAgent {
    fn known(&self, _: &Ctx) -> Result<KnownDaemons, AgentError> {
        Ok(self.known.lock().unwrap().clone())
    }

    fn pair_uri(
        &self,
        _: &Ctx,
        uri: &str,
        join: bool,
        _: Instant,
    ) -> Result<PairOutcome, AgentError> {
        self.call(format!("pair_uri join={join}"));
        if let Some(e) = self.pair_error.lock().unwrap().clone() {
            return Err(e);
        }
        let u = PairUri::parse(uri).map_err(|e| AgentError::Invalid(e.to_string()))?;
        let key = self
            .keys
            .lock()
            .unwrap()
            .iter()
            .find(|k| k.key_id() == u.daemon_key_id)
            .cloned()
            .ok_or(AgentError::KeyChanged)?;
        Ok(self.paired(key, &u.daemon_name, u.endpoints, u.role))
    }

    fn pair_check(
        &self,
        _: &Ctx,
        endpoint: &str,
        _: &str,
        _: Instant,
    ) -> Result<[u8; 16], AgentError> {
        self.call(format!("check {endpoint}"));
        self.check_key
            .lock()
            .unwrap()
            .as_ref()
            .map(|k| k.key_id().0)
            .ok_or_else(|| AgentError::Unreachable("no".into()))
    }

    fn pair_short(
        &self,
        _: &Ctx,
        endpoint: &str,
        _: &str,
        expect: [u8; 16],
        _: Instant,
    ) -> Result<PairOutcome, AgentError> {
        self.call(format!("short {endpoint}"));
        let key = self.check_key.lock().unwrap().clone().unwrap();
        if key.key_id().0 != expect {
            return Err(AgentError::KeyChanged);
        }
        Ok(self.paired(key, "short host", vec![endpoint.to_owned()], Role::Admin))
    }

    fn leave(&self, _: &Arc<Ctx>, d: &KeyId, _: AgentPref, _: Instant) -> Result<(), AgentError> {
        self.call(format!("leave {}", d.hex()));
        match self.leave_error.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn renew(
        &self,
        _: &Arc<Ctx>,
        d: &KeyId,
        pref: AgentPref,
        _: Instant,
        now_ms: u64,
        within_ms: u64,
    ) -> Result<bool, AgentError> {
        self.call(format!("renew {} {pref:?} {now_ms} {within_ms}", d.hex()));
        let r = self
            .renew_result
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Ok(true));
        if r == Ok(true) {
            self.tickets.lock().unwrap().insert(d.0, now_ms + 24 * H);
        }
        r
    }

    fn ticket_expiry(&self, _: &Ctx, d: &KeyId) -> Option<u64> {
        self.tickets.lock().unwrap().get(&d.0).copied()
    }

    fn forget(&self, _: &Ctx, d: &KeyId) -> Result<(), AgentError> {
        self.call(format!("forget {}", d.hex()));
        self.known
            .lock()
            .unwrap()
            .daemons
            .retain(|k| k.key.key_id() != *d);
        self.tickets.lock().unwrap().remove(&d.0);
        Ok(())
    }
}

// ------------------------------------------------------------------ setup

struct Env {
    dir: PathBuf,
    core: Arc<MobileCore>,
    fake: Arc<FakeAgent>,
    events: Arc<RecordingCoreEvents>,
    clock: Arc<ManualClock>,
    signer: Arc<CountingSigner>,
    store: Arc<MemoryKeyStore>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.core.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fresh_dir(name: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mhosts-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn core_over(dir: &Path, fake: &Arc<FakeAgent>) -> Env {
    let events = Arc::new(RecordingCoreEvents::default());
    let clock = Arc::new(ManualClock::new(T0));
    let signer = Arc::new(CountingSigner::default());
    let store = Arc::new(MemoryKeyStore::default());
    let core = MobileCore::with_clock(
        config(dir),
        Arc::clone(&signer) as Arc<dyn PlatformSigner>,
        Arc::clone(&store) as Arc<dyn PlatformKeyStore>,
        Arc::new(TestTrust::new(&[])),
        Arc::clone(&events) as Arc<dyn crate::api::CoreEvents>,
        Arc::clone(&clock) as Arc<dyn crate::api::rt::Clock>,
    )
    .unwrap();
    core.ctx()
        .hosts
        .set_fake(Arc::clone(fake) as Arc<dyn AgentOps>);
    reload(core.ctx());
    Env {
        dir: dir.to_path_buf(),
        core,
        fake: Arc::clone(fake),
        events,
        clock,
        signer,
        store,
    }
}

fn env(name: &str) -> Env {
    core_over(&fresh_dir(name), &Arc::new(FakeAgent::default()))
}

/// A second core over the same directory and agent (a restart).
fn restart(e: &Env) -> Arc<MobileCore> {
    let core = MobileCore::with_clock(
        config(&e.dir),
        Arc::new(SoftwareSigner::default()),
        Arc::new(MemoryKeyStore::default()),
        Arc::new(TestTrust::new(&[])),
        Arc::new(RecordingCoreEvents::default()),
        Arc::new(ManualClock::new(T0)),
    )
    .unwrap();
    core.ctx()
        .hosts
        .set_fake(Arc::clone(&e.fake) as Arc<dyn AgentOps>);
    reload(core.ctx());
    core
}

impl Env {
    fn ctx(&self) -> &Arc<Ctx> {
        self.core.ctx()
    }

    fn state(&self, rel: &str) -> PathBuf {
        self.dir.join("state").join(rel)
    }

    fn uri(&self, key: &PublicKey, name: &str, expires_ms: u64, join: bool) -> String {
        PairUri {
            daemon_key_id: key.key_id(),
            daemon_name: name.to_owned(),
            endpoints: vec!["10.9.8.7:7000".to_owned()],
            broker: None,
            inv_id: [1; 16],
            secret: Secret::new(&[2; 32]),
            expires_ms,
            role: Role::ReadWrite,
            join: join.then(|| Secret::new(&[3; 32])),
        }
        .to_string()
    }

    /// Pairs one host by URI and returns its id.
    fn pair_one(&self, name: &str) -> String {
        let k = self.fake.add_key();
        let uri = self.uri(&k, name, T0 + H, false);
        self.core.pair_sync(uri).unwrap().id
    }

    fn logs(&self) -> Vec<String> {
        self.events
            .0
            .snapshot()
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::Log(_, m) => Some(m),
                _ => None,
            })
            .collect()
    }

    fn alerts(&self) -> Vec<(String, HostAlert)> {
        self.events
            .0
            .snapshot()
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::HostAlert(h, a) => Some((h, a)),
                _ => None,
            })
            .collect()
    }
}

/// Blocking forms of the async functions (host tests only).
trait Blocking {
    fn pair_sync(&self, uri: String) -> Result<HostSummary, CoreError>;
}

impl Blocking for Arc<MobileCore> {
    fn pair_sync(&self, uri: String) -> Result<HostSummary, CoreError> {
        pair(self.ctx(), uri).wait(WAIT)
    }
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < end, "condition not reached");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

// ------------------------------------------------------------------ start

#[test]
fn start_succeeds_with_nothing_stored_and_creates_no_key() {
    let e = env("start");
    assert!(e.core.hosts().is_empty());
    assert_eq!(e.core.host("00".repeat(16)), None);
    assert_eq!(e.core.last_view(), None);
    let s = e.core.settings();
    assert_eq!(s.theme, crabitty_theme::DEFAULT_THEME);
    assert_eq!(s.device_name, "test phone");
    assert_eq!(s.osc52, Osc52Policy::Ask);
    assert!(s.secure_screen && s.clipboard_clear && !s.app_lock && !s.push_enabled);
    assert_eq!(s.relay_url_redacted, None);
    assert!(s.key_row.contains(&KeyRowItem::FunctionPage));
    // Listing, settings, diagnostics and themes never create the device key.
    let _ = e.core.diagnostics();
    let _ = e.core.themes();
    assert_eq!(e.signer.ensures.load(Ordering::SeqCst), 0);
    // Nothing was written either.
    assert!(!e.state("mobile").exists());
}

#[test]
fn the_device_key_is_created_on_first_use_only() {
    let e = env("devkey");
    assert_eq!(e.signer.ensures.load(Ordering::SeqCst), 0);
    assert_eq!(
        e.core.device_hardware(),
        crate::api::HardwareLevel::Software
    );
    let f = e.core.device_fingerprint().unwrap();
    assert!(f.starts_with("SHA256:") && f.len() == 7 + 22, "{f}");
    assert_eq!(e.signer.ensures.load(Ordering::SeqCst), 1);
    assert_eq!(e.core.device_fingerprint().unwrap(), f);
    assert_eq!(e.signer.ensures.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------- pairing

#[test]
fn parse_pair_input_previews_invitations_and_join_codes_offline() {
    let e = env("preview");
    let k = e.fake.add_key();
    let p = parse_pair_input(e.uri(&k, "desk", T0 + H, true));
    assert_eq!(p.kind, PairInputKind::Invitation);
    assert_eq!(p.daemon_name.as_deref(), Some("desk"));
    assert_eq!(
        p.fingerprint,
        Some(fingerprint_of(k.key_id().hex()).unwrap())
    );
    assert_eq!(p.role, Some(DeviceRole::ReadWrite));
    assert_eq!(p.expires_ms, Some(T0 + H));
    assert_eq!(p.direct, vec!["10.9.8.7:7000".to_owned()]);
    assert!(!p.hosted && p.joins_sync);
    let j = JoinUri {
        sync_url: "https://sync.example.org".to_owned(),
        mailbox_id: [3; 16],
        join: Secret::new(&[4; 32]),
        expires_ms: T0 + H,
    }
    .to_string();
    let p = parse_pair_input(format!("  {j}\n"));
    assert_eq!(p.kind, PairInputKind::SyncJoin);
    assert_eq!(p.daemon_name, None);
    for junk in [
        "",
        "hello",
        "https://example.org",
        "x".repeat(5000).as_str(),
    ] {
        assert_eq!(
            parse_pair_input(junk.to_owned()).kind,
            PairInputKind::Unknown
        );
    }
    assert!(e.fake.calls().is_empty(), "offline");
}

#[test]
fn fingerprint_of_takes_a_key_id() {
    let f = fingerprint_of("ab".repeat(16)).unwrap();
    assert_eq!(f, crabitty_session_client::fingerprint(&[0xab; 16]));
    for bad in [
        "",
        "ab",
        "AB".repeat(16).as_str(),
        "zz".repeat(16).as_str(),
        "ab".repeat(17).as_str(),
    ] {
        assert!(matches!(
            fingerprint_of(bad.to_owned()),
            Err(CoreError::Invalid { .. })
        ));
    }
}

#[test]
fn pair_by_uri_records_the_host() {
    let e = env("pair");
    let k = e.fake.add_key();
    let s = e.core.pair_sync(e.uri(&k, "desk", T0 + H, false)).unwrap();
    let id = k.key_id().hex();
    assert_eq!(s.id, id);
    assert_eq!(s.name, "desk");
    assert_eq!(s.fingerprint, fingerprint_of(id.clone()).unwrap());
    assert_eq!(s.role, DeviceRole::ReadWrite);
    assert_eq!(s.endpoints, vec!["10.9.8.7:7000".to_owned()]);
    assert_eq!(s.route_pref, RoutePref::Auto);
    assert!(!s.hosted && !s.key_changed && !s.rotating);
    assert_eq!(s.push, crate::api::PushState::Off);
    assert_eq!(e.core.hosts(), vec![s.clone()]);
    assert_eq!(e.core.host(id.clone()), Some(s));
    assert!(e.events.0.snapshot().contains(&CoreEvent::HostsChanged));
    assert_eq!(e.fake.calls(), vec!["pair_uri join=false".to_owned()]);
    let file = e.state("mobile/hosts.json");
    assert!(std::fs::read_to_string(&file).unwrap().contains(&id));
    #[cfg(unix)]
    {
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&e.state("mobile")), 0o700);
    }
}

#[test]
fn pair_refuses_bad_expired_and_join_codes_before_dialling() {
    let e = env("pairbad");
    let k = e.fake.add_key();
    assert!(matches!(
        e.core.pair_sync("nonsense".into()),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        e.core.pair_sync(e.uri(&k, "desk", T0, false)),
        Err(CoreError::Expired { .. })
    ));
    let j = JoinUri {
        sync_url: "https://sync.example.org".to_owned(),
        mailbox_id: [3; 16],
        join: Secret::new(&[4; 32]),
        expires_ms: T0 + H,
    }
    .to_string();
    match e.core.pair_sync(j) {
        Err(CoreError::Invalid { detail: message }) => assert!(message.contains("theme sync")),
        other => panic!("{other:?}"),
    }
    assert!(e.fake.calls().is_empty());
}

#[test]
fn pairing_errors_are_the_cores_own_sentences() {
    let e = env("pairerr");
    let k = e.fake.add_key();
    let uri = e.uri(&k, "desk", T0 + H, false);
    *e.fake.pair_error.lock().unwrap() = Some(AgentError::Exists);
    match e.core.pair_sync(uri.clone()) {
        Err(CoreError::Exists { detail: message }) => assert!(message.contains("forget it first")),
        other => panic!("{other:?}"),
    }
    *e.fake.pair_error.lock().unwrap() =
        Some(AgentError::Refused("DAEMON-TEXT from the host".into()));
    match e.core.pair_sync(uri.clone()) {
        Err(CoreError::Refused { detail: message }) => assert!(!message.contains("DAEMON-TEXT")),
        other => panic!("{other:?}"),
    }
    *e.fake.pair_error.lock().unwrap() = Some(AgentError::Unreachable("10.9.8.7".into()));
    match e.core.pair_sync(uri.clone()) {
        Err(CoreError::Unreachable { detail: message }) => assert!(!message.contains("10.9.8.7")),
        other => panic!("{other:?}"),
    }
    *e.fake.pair_error.lock().unwrap() = Some(AgentError::Expired);
    assert!(matches!(
        e.core.pair_sync(uri),
        Err(CoreError::Expired { .. })
    ));
    assert!(e.core.hosts().is_empty());
}

#[test]
fn pairing_with_join_material_hands_it_to_sync_and_still_pairs() {
    let e = env("pairjoin");
    *e.fake.with_join.lock().unwrap() = true;
    let k = e.fake.add_key();
    let s = e.core.pair_sync(e.uri(&k, "desk", T0 + H, true)).unwrap();
    assert_eq!(s.id, k.key_id().hex());
    assert_eq!(e.fake.calls(), vec!["pair_uri join=true".to_owned()]);
}

#[test]
fn the_short_code_needs_the_fingerprint_step_before_any_proof() {
    let e = env("short");
    let k = e.fake.add_key();
    *e.fake.check_key.lock().unwrap() = Some(k.clone());
    let code = crabitty_pairing::short_code_encode([1, 2, 3, 4], &[5; 16]);
    let ep = "desk.lan:7000".to_owned();
    let id = k.key_id().hex();
    // Confirmed without a check: refused, nothing dialled.
    assert!(matches!(
        pair_confirmed(e.ctx(), ep.clone(), code.clone(), id.clone()).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
    assert!(e.fake.calls().is_empty());
    // Bad inputs never dial.
    assert!(matches!(
        pair_check(e.ctx(), "".into(), code.clone()).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        pair_check(e.ctx(), "a b:1".into(), code.clone()).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        pair_check(e.ctx(), ep.clone(), "12345".into()).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
    assert!(e.fake.calls().is_empty());
    // The check shows the key and sends nothing.
    let c = pair_check(e.ctx(), format!(" {ep} "), code.to_lowercase())
        .wait(WAIT)
        .unwrap();
    assert_eq!(c.key_id, id);
    assert_eq!(c.fingerprint, fingerprint_of(id.clone()).unwrap());
    assert_eq!(c.endpoint, ep);
    // Nothing was sent, so nothing named the host.
    assert_eq!(c.daemon_name, None);
    assert_eq!(e.fake.calls(), vec![format!("check {ep}")]);
    assert!(e.core.hosts().is_empty());
    // Another key than the one shown: refused before any dial.
    assert!(matches!(
        pair_confirmed(e.ctx(), ep.clone(), code.clone(), "ab".repeat(16)).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
    // Another code or address than the one checked: refused too.
    let other = crabitty_pairing::short_code_encode([9, 9, 9, 9], &[5; 16]);
    assert!(matches!(
        pair_confirmed(e.ctx(), ep.clone(), other, id.clone()).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        pair_confirmed(e.ctx(), "other:7000".into(), code.clone(), id.clone()).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
    assert_eq!(e.fake.calls().len(), 1);
    // The confirmed key pairs.
    let s = pair_confirmed(e.ctx(), ep.clone(), code.clone(), id.clone())
        .wait(WAIT)
        .unwrap();
    assert_eq!(s.id, id);
    assert_eq!(s.role, DeviceRole::Admin);
    assert_eq!(e.fake.calls().last().unwrap(), &format!("short {ep}"));
    // The check is used up.
    assert!(matches!(
        pair_confirmed(e.ctx(), ep, code, id).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
}

#[test]
fn a_fingerprint_check_expires() {
    let e = env("shortexp");
    let k = e.fake.add_key();
    *e.fake.check_key.lock().unwrap() = Some(k.clone());
    let code = crabitty_pairing::short_code_encode([1, 2, 3, 4], &[5; 16]);
    pair_check(e.ctx(), "10.0.0.2:7000".into(), code.clone())
        .wait(WAIT)
        .unwrap();
    e.clock.advance(Duration::from_secs(11 * 60));
    assert!(matches!(
        pair_confirmed(e.ctx(), "10.0.0.2:7000".into(), code, k.key_id().hex()).wait(WAIT),
        Err(CoreError::Invalid { .. })
    ));
}

#[test]
fn a_failed_check_records_nothing() {
    let e = env("shortfail");
    let code = crabitty_pairing::short_code_encode([1, 2, 3, 4], &[5; 16]);
    assert!(matches!(
        pair_check(e.ctx(), "10.0.0.2:7000".into(), code).wait(WAIT),
        Err(CoreError::Unreachable { .. })
    ));
    assert!(inner(e.ctx()).checks.is_empty());
}

// ------------------------------------------------------------ host edits

#[test]
fn labels_and_route_preferences_are_kept_across_a_restart() {
    let e = env("edit");
    let id = e.pair_one("desk");
    let unknown = "cd".repeat(16);
    assert!(matches!(
        e.core.set_host_label(unknown.clone(), Some("x".into())),
        Err(CoreError::NotPaired { .. })
    ));
    assert!(matches!(
        e.core.set_route_pref(unknown, RoutePref::Auto),
        Err(CoreError::NotPaired { .. })
    ));
    assert!(matches!(
        e.core.set_host_label("nope".into(), None),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        e.core.set_host_label(id.clone(), Some("x".repeat(65))),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        e.core
            .set_host_label(id.clone(), Some("bad\u{1b}[31m".into())),
        Err(CoreError::Invalid { .. })
    ));
    e.core
        .set_host_label(id.clone(), Some("  Work  ".into()))
        .unwrap();
    e.core
        .set_route_pref(id.clone(), RoutePref::HostedOnly)
        .unwrap();
    let h = e.core.host(id.clone()).unwrap();
    assert_eq!(h.label.as_deref(), Some("Work"));
    assert_eq!(h.route_pref, RoutePref::HostedOnly);
    let again = restart(&e);
    let h2 = again.host(id.clone()).unwrap();
    assert_eq!(h2.label.as_deref(), Some("Work"));
    assert_eq!(h2.route_pref, RoutePref::HostedOnly);
    again.shutdown();
    e.core.set_host_label(id.clone(), Some(" ".into())).unwrap();
    assert_eq!(e.core.host(id).unwrap().label, None);
}

// --------------------------------------------------------------- forgetting

#[test]
fn forget_host_tells_the_host_then_deletes_locally() {
    let e = env("forget");
    let id = e.pair_one("desk");
    let keep = e.pair_one("other");
    forget_host(e.ctx(), id.clone(), true).wait(WAIT).unwrap();
    assert_eq!(
        &e.fake.calls()[2..],
        &[format!("leave {id}"), format!("forget {id}")]
    );
    assert_eq!(e.core.host(id.clone()), None);
    assert_eq!(e.core.hosts().len(), 1);
    let file = std::fs::read_to_string(e.state("mobile/hosts.json")).unwrap();
    assert!(!file.contains(&id) && file.contains(&keep));
    assert!(matches!(
        forget_host(e.ctx(), id, true).wait(WAIT),
        Err(CoreError::NotPaired { .. })
    ));
}

#[test]
fn an_unreachable_host_is_forgotten_locally() {
    let e = env("forgetoff");
    let id = e.pair_one("desk");
    *e.fake.leave_error.lock().unwrap() = Some(AgentError::Unreachable("x".into()));
    forget_host(e.ctx(), id.clone(), true).wait(WAIT).unwrap();
    assert!(e.core.hosts().is_empty());
    assert!(
        e.logs()
            .iter()
            .any(|l| l.contains("forgotten on this device only"))
    );
    // Without "also tell the host" nothing is sent.
    let id2 = e.pair_one("desk2");
    forget_host(e.ctx(), id2.clone(), false).wait(WAIT).unwrap();
    assert!(!e.fake.calls().contains(&format!("leave {id2}")));
    assert!(e.fake.calls().contains(&format!("forget {id2}")));
}

#[test]
fn forget_everything_removes_hosts_keys_and_state() {
    let e = env("forgetall");
    let a = e.pair_one("a");
    let b = e.pair_one("b");
    let before = e.core.device_fingerprint().unwrap();
    set_relay_url(
        e.ctx(),
        Some("https://TESTKEY-cred@relay.example.org/r".into()),
    )
    .wait(WAIT)
    .unwrap();
    assert!(!e.store.is_empty());
    e.store
        .set(
            format!("{}.relay", crabitty_brand::APP_ID),
            "ticket-x".into(),
            "TESTKEY-t".into(),
        )
        .unwrap();
    e.store
        .set("other.app".into(), "keep".into(), "v".into())
        .unwrap();
    forget_everything(e.ctx()).wait(WAIT).unwrap();
    let calls = e.fake.calls();
    for id in [&a, &b] {
        assert!(calls.contains(&format!("leave {id}")));
        assert!(calls.contains(&format!("forget {id}")));
    }
    assert!(e.core.hosts().is_empty());
    assert_eq!(e.store.len(), 1, "only another service's entry is left");
    assert!(!e.state("mobile").exists() && !e.state("device").exists());
    assert_eq!(e.core.settings().relay_url_redacted, None);
    // A new device key on next use.
    assert_ne!(e.core.device_fingerprint().unwrap(), before);
}

// ------------------------------------------------------------------ settings

#[test]
fn a_settings_file_without_the_read_aloud_switch_stays_valid() {
    let mut j: serde_json::Value =
        serde_json::from_slice(&model::SettingsFile::default().to_json().unwrap()).unwrap();
    j.as_object_mut().unwrap().remove("read_new_output");
    let old = serde_json::to_vec(&j).unwrap();
    let f = model::SettingsFile::from_json(&old).unwrap();
    assert!(!f.read_new_output);
}

#[test]
fn a_promoted_rotation_rekeys_the_host_list_and_the_last_view() {
    let e = env("rekey");
    let d = e.fake.add_known("a", &["10.0.0.1:7000"], false);
    reload(e.ctx());
    let old = d.key.key_id().hex();
    set_host_label(e.ctx(), old.clone(), Some("desk".into())).unwrap();
    let view = LastView {
        host: old.clone(),
        session: "1f".into(),
        pane: Some(3),
    };
    save_last_view(e.ctx(), Some(&view), Some(9)).unwrap();
    // The agent promoted the next key (daemons.json moved to it).
    let next = e.fake.add_key();
    let new = next.key_id().hex();
    e.fake.known.lock().unwrap().daemons[0].key = next;
    e.ctx().broadcast(&Signal::HostRekeyed {
        old: old.clone(),
        new: new.clone(),
    });
    let h = e.core.host(new.clone()).expect("listed under the new id");
    assert_eq!(h.label.as_deref(), Some("desk"));
    assert!(e.core.host(old.clone()).is_none());
    assert_eq!(e.core.last_view().map(|v| v.host), Some(new.clone()));
    let body = std::fs::read_to_string(e.state("mobile/hosts.json")).unwrap();
    assert!(body.contains(&new) && !body.contains(&old));
}

#[test]
fn settings_are_checked_saved_and_read_back() {
    let e = env("settings");
    let mut s = e.core.settings();
    s.font_size = 14.0;
    s.osc52 = Osc52Policy::Never;
    s.key_row = vec![KeyRowItem::Esc, KeyRowItem::Text { text: "|".into() }];
    s.device_name = "My phone".into();
    s.app_lock = true;
    s.app_lock_after_s = 300;
    s.push_enabled = true;
    s.read_new_output = true;
    s.relay_url_redacted = Some("https://ignored.example.org".into());
    e.core.update_settings(s.clone()).unwrap();
    // The user's name is the one pairing sends (5.3 item 5).
    assert_eq!(device_name(e.ctx()), "My phone");
    let mut want = s.clone();
    want.relay_url_redacted = None;
    assert_eq!(e.core.settings(), want);
    let again = restart(&e);
    assert_eq!(again.settings(), want);
    again.shutdown();
    // Refusals leave the file as it was.
    let file = e.state("mobile/settings.json");
    let body = std::fs::read(&file).unwrap();
    for bad in [
        Settings {
            font_size: 50.0,
            ..s.clone()
        },
        Settings {
            font_size: f32::NAN,
            ..s.clone()
        },
        Settings {
            app_lock_after_s: 7,
            ..s.clone()
        },
        Settings {
            device_name: "x".repeat(65),
            ..s.clone()
        },
        Settings {
            theme: String::new(),
            ..s.clone()
        },
        Settings {
            key_row: vec![KeyRowItem::Text {
                text: String::new(),
            }],
            ..s.clone()
        },
        Settings {
            key_row: vec![KeyRowItem::Esc; 33],
            ..s.clone()
        },
    ] {
        assert!(
            matches!(e.core.update_settings(bad), Err(CoreError::Invalid { .. })),
            "accepted"
        );
    }
    assert_eq!(std::fs::read(&file).unwrap(), body);
    // The platform's name clears the label.
    s.device_name = "test phone".into();
    e.core.update_settings(s).unwrap();
    assert!(!std::fs::read_to_string(&file).unwrap().contains("My phone"));
}

#[test]
fn service_urls_keep_their_credential_in_the_key_store_only() {
    let e = env("urls");
    let svc = format!("{}.services", crabitty_brand::APP_ID);
    set_relay_url(
        e.ctx(),
        Some(" https://TESTKEY-cred@relay.example.org/r ".into()),
    )
    .wait(WAIT)
    .unwrap();
    let s = e.core.settings();
    let red = s.relay_url_redacted.unwrap();
    assert!(
        red.contains("\u{2022}") && red.contains("relay.example.org"),
        "{red}"
    );
    assert!(!red.contains("TESTKEY"));
    assert_eq!(
        e.store.get(svc.clone(), "relay".into()).unwrap().as_deref(),
        Some("TESTKEY-cred")
    );
    let body = std::fs::read_to_string(e.state("mobile/settings.json")).unwrap();
    assert!(!body.contains("TESTKEY") && body.contains("relay.example.org"));
    // Without a credential: the old one goes.
    set_relay_url(e.ctx(), Some("https://relay.example.org".into()))
        .wait(WAIT)
        .unwrap();
    assert_eq!(e.store.get(svc.clone(), "relay".into()).unwrap(), None);
    assert_eq!(
        e.core.settings().relay_url_redacted.as_deref(),
        Some("https://relay.example.org")
    );
    for bad in ["not a url", "http://relay.example.org", "ftp://x"] {
        assert!(matches!(
            set_relay_url(e.ctx(), Some(bad.into())).wait(WAIT),
            Err(CoreError::Invalid { .. })
        ));
    }
    set_relay_url(e.ctx(), None).wait(WAIT).unwrap();
    assert_eq!(e.core.settings().relay_url_redacted, None);
    // The sync URL likewise.
    set_sync_url(e.ctx(), Some("https://TESTKEY-s@sync.example.org".into()))
        .wait(WAIT)
        .unwrap();
    assert_eq!(
        e.store.get(svc.clone(), "sync".into()).unwrap().as_deref(),
        Some("TESTKEY-s")
    );
    assert!(e.core.settings().sync_url_redacted.is_some());
    set_sync_url(e.ctx(), Some(String::new()))
        .wait(WAIT)
        .unwrap();
    assert_eq!(e.core.settings().sync_url_redacted, None);
    assert_eq!(e.store.get(svc, "sync".into()).unwrap(), None);
}

#[test]
fn themes_list_bundled_then_synced() {
    let e = env("themes");
    let t = e.core.themes();
    assert!(
        t.iter()
            .any(|t| t.name == crabitty_theme::DEFAULT_THEME && t.source == ThemeSource::Bundled)
    );
    let dir = e.state("mobile/themes");
    super::files::ensure_dir(&dir, super::files::Owner::of(&e.state(""))).unwrap();
    std::fs::write(dir.join("ocean.toml"), "x").unwrap();
    std::fs::write(dir.join("notes.txt"), "x").unwrap();
    let t = e.core.themes();
    let synced: Vec<_> = t
        .iter()
        .filter(|t| t.source == ThemeSource::Synced)
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(synced, vec!["ocean"]);
}

#[test]
fn diagnostics_are_redacted() {
    let e = env("diag");
    let k = e.fake.add_key();
    e.core
        .pair_sync(e.uri(&k, "SECRET-HOSTNAME", T0 + H, false))
        .unwrap();
    set_relay_url(
        e.ctx(),
        Some("https://TESTKEY-cred@relay.example.org/r".into()),
    )
    .wait(WAIT)
    .unwrap();
    let d = e.core.diagnostics();
    assert!(d.contains(crabitty_brand::PRODUCT_NAME));
    assert!(d.contains("hosts: 1"), "{d}");
    assert!(d.contains("relay yes"), "{d}");
    for secret in [
        "SECRET-HOSTNAME",
        "10.9.8.7",
        "TESTKEY",
        "relay.example.org",
        k.key_id().hex().as_str(),
        fingerprint_of(k.key_id().hex()).unwrap().as_str(),
    ] {
        assert!(!d.contains(secret), "{secret} in {d}");
    }
    for l in e.logs() {
        assert!(
            !l.contains("TESTKEY") && !l.contains("SECRET-HOSTNAME"),
            "{l}"
        );
    }
}

// --------------------------------------------------------------- last view

#[test]
fn the_last_view_is_saved_restored_and_dropped_with_its_host() {
    let e = env("lastview");
    let id = e.pair_one("desk");
    let v = LastView {
        host: id.clone(),
        session: "a1b".into(),
        pane: Some(3),
    };
    save_last_view(e.ctx(), Some(&v), Some(120)).unwrap();
    assert_eq!(e.core.last_view(), Some(v.clone()));
    let hosts = std::fs::read_to_string(e.state("mobile/hosts.json")).unwrap();
    assert!(hosts.contains("\"a1b\""));
    let again = restart(&e);
    assert_eq!(again.last_view(), Some(v.clone()));
    again.shutdown();
    assert!(matches!(
        save_last_view(
            e.ctx(),
            Some(&LastView {
                host: "ef".repeat(16),
                ..v.clone()
            }),
            None
        ),
        Err(CoreError::NotPaired { .. })
    ));
    assert!(matches!(
        save_last_view(
            e.ctx(),
            Some(&LastView {
                session: "XYZ".into(),
                ..v.clone()
            }),
            None
        ),
        Err(CoreError::Invalid { .. })
    ));
    forget_host(e.ctx(), id, false).wait(WAIT).unwrap();
    assert_eq!(e.core.last_view(), None);
    assert!(!e.state("mobile/last-view.json").exists());
}

// ------------------------------------------------------------------ renewal

fn ticket(e: &Env, d: &KnownDaemon, expires: u64) {
    e.fake
        .tickets
        .lock()
        .unwrap()
        .insert(d.key.key_id().0, expires);
}

#[test]
fn renew_tickets_renews_what_expires_within_12_hours() {
    let e = env("renew");
    let due = e.fake.add_known("due", &["10.0.0.1:7000"], true);
    let later = e.fake.add_known("later", &["10.0.0.2:7000"], true);
    let direct_only = e.fake.add_known("direct", &["10.0.0.3:7000"], false);
    ticket(&e, &due, T0 + 8 * H);
    ticket(&e, &later, T0 + 20 * H);
    reload(e.ctx());
    let r = renew_tickets(e.ctx()).wait(WAIT).unwrap();
    assert_eq!(
        r,
        RenewReport {
            renewed: 1,
            failed: 0,
            expired: 0
        }
    );
    let calls = e.fake.calls();
    // Asked now, with the scheduled job's 12-hour window.
    assert_eq!(
        calls,
        vec![format!(
            "renew {} Auto {T0} {}",
            due.key.key_id().hex(),
            12 * H
        )]
    );
    let _ = direct_only;
    let h = e.core.host(due.key.key_id().hex()).unwrap();
    assert_eq!(h.ticket_expires_ms, Some(T0 + 24 * H));
}

#[test]
fn an_expired_ticket_uses_a_direct_route_or_counts_as_expired() {
    let e = env("expired");
    let with_direct = e.fake.add_known("d", &["10.0.0.1:7000"], true);
    let hosted_only = e.fake.add_known("h", &[], true);
    ticket(&e, &with_direct, T0 - 1);
    ticket(&e, &hosted_only, T0 - 1);
    reload(e.ctx());
    let r = renew_tickets(e.ctx()).wait(WAIT).unwrap();
    assert_eq!((r.renewed, r.expired, r.failed), (1, 1, 0));
    assert_eq!(
        e.fake.calls(),
        vec![format!(
            "renew {} DirectOnly {T0} {}",
            with_direct.key.key_id().hex(),
            12 * H
        )]
    );
    assert!(
        e.alerts()
            .contains(&(hosted_only.key.key_id().hex(), HostAlert::TicketExpired))
    );
}

#[test]
fn failed_renewals_alert_and_a_changed_key_is_kept() {
    let e = env("renewfail");
    let a = e.fake.add_known("a", &["10.0.0.1:7000"], true);
    ticket(&e, &a, T0 + 2 * H);
    reload(e.ctx());
    *e.fake.renew_result.lock().unwrap() = Some(Err(AgentError::Unreachable("x".into())));
    let r = renew_tickets(e.ctx()).wait(WAIT).unwrap();
    assert_eq!(r.failed, 1);
    let id = a.key.key_id().hex();
    assert!(e.alerts().contains(&(
        id.clone(),
        HostAlert::TicketExpiring {
            expires_ms: T0 + 2 * H
        }
    )));
    *e.fake.renew_result.lock().unwrap() = Some(Err(AgentError::KeyChanged));
    let r = renew_tickets(e.ctx()).wait(WAIT).unwrap();
    assert_eq!(r.failed, 1);
    assert!(e.alerts().contains(&(id.clone(), HostAlert::KeyChanged)));
    assert!(e.core.host(id.clone()).unwrap().key_changed);
    // A host whose key changed is not dialled again, nor told when forgotten.
    let n = e.fake.calls().len();
    let r = renew_tickets(e.ctx()).wait(WAIT).unwrap();
    assert_eq!(r, RenewReport::default());
    forget_host(e.ctx(), id.clone(), true).wait(WAIT).unwrap();
    assert_eq!(&e.fake.calls()[n..], &[format!("forget {id}")]);
}

/// A host that refused this device as not paired (`Signal::HostRevoked`,
/// raised by the term module) is marked in `hosts.json`, alerted, and not
/// dialled again: a connect is refused locally with the core's sentence
/// and the alert repeats, so the shell can offer pairing again or removing
/// it. Pairing again clears the mark.
#[test]
fn a_revoked_host_is_marked_alerted_and_not_dialled_until_paired_again() {
    let e = env("revoked");
    let k = e.fake.add_key();
    let uri = e.uri(&k, "desk", T0 + H, false);
    let id = e.core.pair_sync(uri).unwrap().id;
    let revoked = |e: &Env| {
        e.alerts()
            .iter()
            .filter(|a| **a == (id.clone(), HostAlert::Revoked))
            .count()
    };
    assert!(!e.core.host(id.clone()).unwrap().revoked);
    e.ctx().broadcast(&Signal::HostRevoked { host: id.clone() });
    wait_until(|| revoked(&e) == 1);
    assert!(is_revoked(e.ctx(), &id));
    assert!(e.core.host(id.clone()).unwrap().revoked);
    let hosts = std::fs::read_to_string(e.state("mobile/hosts.json")).unwrap();
    assert!(hosts.contains("\"revoked_ms\""), "{hosts}");
    let n = e.fake.calls().len();
    match crate::term::sessions(e.ctx(), id.clone()).wait(WAIT) {
        Err(CoreError::Refused { detail }) => assert!(detail.contains("pair again"), "{detail}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.fake.calls().len(), n, "no network use");
    assert_eq!(revoked(&e), 2);
    // The mark survives a restart, and the summary says so before any
    // connection.
    let again = restart(&e);
    assert!(is_revoked(again.ctx(), &id));
    assert!(again.host(id.clone()).unwrap().revoked);
    again.shutdown();
    // An unknown host is not marked.
    e.ctx().broadcast(&Signal::HostRevoked {
        host: "cd".repeat(16),
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!is_revoked(e.ctx(), &"cd".repeat(16)));
    // Pairing again clears it.
    let uri = e.uri(&k, "desk", T0 + H, false);
    let paired = e.core.pair_sync(uri).unwrap();
    assert_eq!(paired.id, id);
    assert!(!paired.revoked);
    assert!(!is_revoked(e.ctx(), &id));
    let hosts = std::fs::read_to_string(e.state("mobile/hosts.json")).unwrap();
    assert!(!hosts.contains("revoked_ms"), "{hosts}");
}

/// 7.3: the role a host's hello last gave this device is kept in
/// `hosts.json` and is the summary's role (the host is authoritative:
/// lowered, or raised above the pairing's), after a restart too; each
/// change fires `on_hosts_changed`, a repeat does not; pairing again
/// forgets it. The pairing's own role is kept apart in `daemons.json`.
#[test]
fn the_role_a_host_reports_is_recorded_and_is_the_summarys() {
    let e = env("role");
    let k = e.fake.add_key();
    let uri = e.uri(&k, "desk", T0 + H, false);
    let id = e.core.pair_sync(uri).unwrap().id;
    let paired = e.core.host(id.clone()).unwrap().role;
    assert_eq!(paired, DeviceRole::ReadWrite);
    let changes = |e: &Env| {
        e.events
            .0
            .snapshot()
            .iter()
            .filter(|x| matches!(x, CoreEvent::HostsChanged))
            .count()
    };
    let n = changes(&e);
    role_reported(e.ctx(), &id, DeviceRole::ReadOnly);
    assert_eq!(e.core.host(id.clone()).unwrap().role, DeviceRole::ReadOnly);
    assert_eq!(paired_role(e.ctx(), &id), Some(DeviceRole::ReadWrite));
    assert_eq!(changes(&e), n + 1);
    role_reported(e.ctx(), &id, DeviceRole::ReadOnly);
    assert_eq!(changes(&e), n + 1, "no change, no event");
    let hosts = std::fs::read_to_string(e.state("mobile/hosts.json")).unwrap();
    assert!(hosts.contains("\"role\": \"ro\""), "{hosts}");
    let again = restart(&e);
    assert_eq!(again.host(id.clone()).unwrap().role, DeviceRole::ReadOnly);
    again.shutdown();
    // Raised above the pairing's role: shown as the host says, after a
    // restart too.
    role_reported(e.ctx(), &id, DeviceRole::Admin);
    assert_eq!(e.core.host(id.clone()).unwrap().role, DeviceRole::Admin);
    assert_eq!(paired_role(e.ctx(), &id), Some(DeviceRole::ReadWrite));
    assert_eq!(changes(&e), n + 2);
    let again = restart(&e);
    assert_eq!(again.host(id.clone()).unwrap().role, DeviceRole::Admin);
    again.shutdown();
    role_reported(e.ctx(), &id, DeviceRole::ReadOnly);
    // An unknown host is not recorded.
    role_reported(e.ctx(), &"cd".repeat(16), DeviceRole::ReadOnly);
    assert_eq!(changes(&e), n + 3);
    // Pairing again forgets the reported role.
    let uri = e.uri(&k, "desk", T0 + H, false);
    assert_eq!(e.core.pair_sync(uri).unwrap().role, DeviceRole::ReadWrite);
    let hosts = std::fs::read_to_string(e.state("mobile/hosts.json")).unwrap();
    assert!(!hosts.contains("\"role\""), "{hosts}");
}

// ---------------------------------------------------------------- lifecycle

#[test]
fn foreground_reloads_and_renews_due_tickets_at_most_every_10_minutes() {
    let e = env("fg");
    let a = e.fake.add_known("a", &["10.0.0.1:7000"], true);
    ticket(&e, &a, T0 + 2 * H);
    assert!(e.core.hosts().is_empty(), "not read yet");
    e.core.on_foreground();
    wait_until(|| e.fake.calls().iter().any(|c| c.starts_with("renew")));
    wait_until(|| !inner(e.ctx()).renewing);
    assert_eq!(e.core.hosts().len(), 1);
    // The agent's own 6-hour rule.
    assert_eq!(
        e.fake.calls(),
        vec![format!(
            "renew {} Auto {T0} {}",
            a.key.key_id().hex(),
            6 * H
        )]
    );
    ticket(&e, &a, T0 + 2 * H);
    e.core.on_foreground();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(e.fake.calls().len(), 1);
    e.clock.advance(Duration::from_secs(11 * 60));
    e.core.on_foreground();
    wait_until(|| e.fake.calls().len() == 2);
    // Signals the module ignores do nothing; after shutdown nothing runs.
    e.core.on_background();
    e.core.on_network_changed(crate::api::NetworkKind::Cellular);
    e.core.on_memory_warning();
    e.ctx().broadcast(&Signal::Shutdown);
    assert!(inner(e.ctx()).shut);
}

#[test]
fn host_connected_records_the_time() {
    let e = env("connected");
    let id = e.pair_one("desk");
    e.clock.advance(Duration::from_secs(5));
    e.ctx()
        .broadcast(&Signal::HostConnected { host: id.clone() });
    wait_until(|| e.core.host(id.clone()).unwrap().last_connected_ms.is_some());
    assert_eq!(e.core.host(id).unwrap().last_connected_ms, Some(T0 + 5_000));
}

#[test]
fn start_reads_ticket_expiries_in_the_background() {
    let e = env("starttickets");
    let a = e.fake.add_known("a", &[], true);
    ticket(&e, &a, T0 + 3 * H);
    let again = restart(&e);
    // `start` ran before the fake was set; a foreground pass reads them.
    again.on_foreground();
    let id = a.key.key_id().hex();
    wait_until(|| {
        again
            .host(id.clone())
            .and_then(|h| h.ticket_expires_ms)
            .is_some()
    });
    again.shutdown();
}

// ---------------------------------------------------------- file discipline

/// A core over `dir` with the real agent (daemons.json from disk).
#[cfg(unix)]
fn real_core(dir: &Path) -> (Arc<MobileCore>, Arc<RecordingCoreEvents>) {
    let events = Arc::new(RecordingCoreEvents::default());
    let core = MobileCore::with_clock(
        config(dir),
        Arc::new(SoftwareSigner::default()),
        Arc::new(MemoryKeyStore::default()),
        Arc::new(TestTrust::new(&[])),
        Arc::clone(&events) as Arc<dyn crate::api::CoreEvents>,
        Arc::new(ManualClock::new(T0)),
    )
    .unwrap();
    (core, events)
}

#[cfg(unix)]
fn mobile_dir(dir: &Path) -> PathBuf {
    let m = dir.join("state").join("mobile");
    super::files::ensure_dir(&m, super::files::Owner::of(&dir.join("state"))).unwrap();
    m
}

#[cfg(unix)]
fn private(p: &Path, body: &[u8]) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(unix)]
#[test]
fn a_planted_link_is_refused_and_never_repaired() {
    let dir = fresh_dir("link");
    let m = mobile_dir(&dir);
    let target = dir.join("elsewhere.json");
    private(&target, br#"{"v":1,"hosts":[]}"#);
    std::os::unix::fs::symlink(&target, m.join("hosts.json")).unwrap();
    std::os::unix::fs::symlink(&target, m.join("last-view.json")).unwrap();
    let (core, events) = real_core(&dir);
    assert!(core.diagnostics().contains("hosts.json refused"));
    assert!(core.last_view().is_none());
    assert!(
        events
            .0
            .snapshot()
            .iter()
            .any(|e| matches!(e, CoreEvent::Log(LogLevel::Warn, m) if m.contains("symbolic link")))
    );
    assert!(matches!(
        modify_hosts(core.ctx(), |_| ()),
        Err(CoreError::Storage { .. })
    ));
    assert!(
        std::fs::symlink_metadata(m.join("hosts.json"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read(&target).unwrap(),
        br#"{"v":1,"hosts":[]}"#.to_vec()
    );
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn damaged_or_loose_files_are_refused_and_left_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let cases: Vec<(&str, Vec<u8>, u32)> = vec![
        ("garbage", b"{not json".to_vec(), 0o600),
        ("version", br#"{"v":2,"hosts":[]}"#.to_vec(), 0o600),
        ("unknown", br#"{"v":1,"hosts":[],"extra":1}"#.to_vec(), 0o600),
        ("repeated", br#"{"v":1,"hosts":[],"hosts":[]}"#.to_vec(), 0o600),
        (
            "badid",
            br#"{"v":1,"hosts":[{"id":"XY","label":null,"route":"auto","push":true,"key_changed_ms":null,"last_connected_ms":null,"last_session":null,"last_pane":null}]}"#.to_vec(),
            0o600,
        ),
        ("loose", br#"{"v":1,"hosts":[]}"#.to_vec(), 0o644),
        ("big", vec![b' '; FILE_CAP + 1], 0o600),
    ];
    for (name, body, m) in cases {
        let dir = fresh_dir(name);
        let md = mobile_dir(&dir);
        let p = md.join("hosts.json");
        std::fs::write(&p, &body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(m)).unwrap();
        let (core, _) = real_core(&dir);
        assert!(
            core.diagnostics().contains("hosts.json refused"),
            "{name}: {}",
            core.diagnostics()
        );
        assert!(matches!(
            modify_hosts(core.ctx(), |_| ()),
            Err(CoreError::Storage { .. })
        ));
        assert_eq!(std::fs::read(&p).unwrap(), body, "{name}: repaired");
        assert_eq!(mode(&p), m);
        core.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(unix)]
#[test]
fn a_damaged_settings_file_shows_defaults_and_refuses_changes() {
    let dir = fresh_dir("badsettings");
    let m = mobile_dir(&dir);
    let p = m.join("settings.json");
    private(&p, b"[]");
    let (core, _) = real_core(&dir);
    assert_eq!(core.settings().theme, crabitty_theme::DEFAULT_THEME);
    assert!(matches!(
        core.update_settings(core.settings()),
        Err(CoreError::Storage { .. })
    ));
    assert!(matches!(
        set_relay_url(core.ctx(), Some("https://relay.example.org".into())).wait(WAIT),
        Err(CoreError::Storage { .. })
    ));
    assert_eq!(std::fs::read(&p).unwrap(), b"[]");
    assert!(core.diagnostics().contains("settings.json refused"));
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn special_files_and_bad_directories_are_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    // A socket in place of the file.
    let dir = fresh_dir("socket");
    let m = mobile_dir(&dir);
    let _l = std::os::unix::net::UnixListener::bind(m.join("hosts.json")).unwrap();
    let (core, _) = real_core(&dir);
    assert!(core.diagnostics().contains("hosts.json refused"));
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    // A directory writable by others.
    let dir = fresh_dir("opendir");
    let m = mobile_dir(&dir);
    private(&m.join("hosts.json"), br#"{"v":1,"hosts":[]}"#);
    std::fs::set_permissions(&m, std::fs::Permissions::from_mode(0o777)).unwrap();
    let (core, _) = real_core(&dir);
    assert!(core.diagnostics().contains("hosts.json refused"));
    assert!(matches!(
        core.update_settings(core.settings()),
        Err(CoreError::Storage { .. })
    ));
    assert_eq!(mode(&m), 0o777, "never repaired");
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    // The directory itself a link.
    let dir = fresh_dir("dirlink");
    let real = dir.join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    private(&real.join("hosts.json"), br#"{"v":1,"hosts":[]}"#);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::os::unix::fs::symlink(&real, dir.join("state").join("mobile")).unwrap();
    let (core, _) = real_core(&dir);
    assert!(core.diagnostics().contains("hosts.json refused"));
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_damaged_daemons_file_lists_no_hosts() {
    let dir = fresh_dir("daemons");
    let d = dir.join("state").join("device");
    super::files::ensure_dir(&d, super::files::Owner::of(&dir.join("state"))).unwrap();
    private(&d.join("daemons.json"), b"{");
    let (core, events) = real_core(&dir);
    assert!(core.hosts().is_empty());
    assert!(core.diagnostics().contains("daemons.json refused"));
    assert!(
        events
            .0
            .snapshot()
            .iter()
            .any(|e| matches!(e, CoreEvent::Log(LogLevel::Warn, m) if m.contains("daemons.json")))
    );
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writes_are_atomic_private_and_leave_no_temporary_files() {
    let e = env("atomic");
    let mut s = e.core.settings();
    for size in [7.0, 8.0, 9.0] {
        s.font_size = size;
        e.core.update_settings(s.clone()).unwrap();
    }
    let names: Vec<String> = std::fs::read_dir(e.state("mobile"))
        .unwrap()
        .map(|d| d.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, vec!["settings.json".to_owned()]);
    #[cfg(unix)]
    assert_eq!(mode(&e.state("mobile/settings.json")), 0o600);
}

// --------------------------------------------------------------- the model

#[test]
fn the_file_formats_round_trip_and_refuse_bad_values() {
    let mut h = HostsFile::default();
    h.entry(&"ab".repeat(16), true).label = Some("Work".into());
    let b = h.to_json().unwrap();
    assert_eq!(HostsFile::from_json(&b).unwrap(), h);
    // The reported role: stored as a word, absent when unknown.
    assert!(!String::from_utf8_lossy(&b).contains("role"));
    h.hosts[0].role = Some(model::RoleJson::Admin);
    let b = h.to_json().unwrap();
    assert!(String::from_utf8_lossy(&b).contains("\"role\": \"admin\""));
    assert_eq!(HostsFile::from_json(&b).unwrap(), h);
    let bad = String::from_utf8_lossy(&b).replace("\"admin\"", "\"root\"");
    assert!(HostsFile::from_json(bad.as_bytes()).is_err());
    h.hosts.push(h.hosts[0].clone());
    assert!(h.to_json().is_err(), "a host twice");
    let s = SettingsFile::default();
    assert_eq!(SettingsFile::from_json(&s.to_json().unwrap()).unwrap(), s);
    let with_cred = SettingsFile {
        relay_url: Some("https://x@relay.example.org".into()),
        ..SettingsFile::default()
    };
    assert!(with_cred.to_json().is_err(), "a credential in the file");
    let orphan = SettingsFile {
        relay_credential: true,
        ..SettingsFile::default()
    };
    assert!(orphan.to_json().is_err());
    let v = LastViewFile {
        v: 1,
        host: "ab".repeat(16),
        session: "ff".into(),
        pane: None,
        scroll: Some(9),
    };
    assert_eq!(LastViewFile::from_json(&v.to_json().unwrap()).unwrap(), v);
    assert!(LastViewFile::from_json(br#"{"v":1,"host":"x","session":"00"}"#).is_err());
    assert!(
        LastViewFile::from_json(
            br#"{"v":1,"host":"abababababababababababababababab","session":"00","pane":null,"scroll":null,"x":1}"#
        )
        .is_err()
    );
}
