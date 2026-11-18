//! Fakes of the foreign traits for host tests (mobile spec 11.5; W0
//! complete; `cfg(any(test, feature = "testing"))`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hermitty_crypto::Identity;
use rustls::RootCertStore;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

use crate::api::platform::fixed_to_der;
use crate::api::rt::Clock;
use crate::api::{
    AgentSession, AgentsEvents, ClipboardRequest, ConnState, CoreConfig, CoreEvents, HardwareLevel,
    HostAlert, LayoutSummary, LogLevel, MobilePlatform, PermissionOutcome, PermissionRequest,
    PlatformError, PlatformKeyStore, PlatformSigner, PlatformTrust, PromptInfo, Rect,
    SelectionInfo, SyncInfo, TerminalEvents, TranscriptEntry,
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn failed(m: impl Into<String>) -> PlatformError {
    PlatformError::Failed { detail: m.into() }
}

/// A `CoreConfig` for tests under `dir`.
#[must_use]
pub fn config(dir: &std::path::Path) -> CoreConfig {
    let s = |p: &str| dir.join(p).to_string_lossy().into_owned();
    CoreConfig {
        state_dir: s("state"),
        cache_dir: s("cache"),
        fonts_dir: s("fonts"),
        platform: MobilePlatform::Android,
        device_name: "test phone".into(),
        app_version: "0.0.0".into(),
    }
}

// ------------------------------------------------------------------ signer

/// [`PlatformSigner`] with software keys (`hermitty_crypto::Identity`),
/// answering DER as a platform does.
#[derive(Default)]
pub struct SoftwareSigner {
    keys: Mutex<BTreeMap<String, Identity>>,
    /// Signatures made (tests count background signing).
    pub signs: AtomicU64,
}

impl PlatformSigner for SoftwareSigner {
    fn ensure_key(&self, alias: String) -> Result<Vec<u8>, PlatformError> {
        let mut keys = lock(&self.keys);
        if !keys.contains_key(&alias) {
            let id = Identity::generate().map_err(|e| failed(e.to_string()))?;
            keys.insert(alias.clone(), id);
        }
        Ok(keys[&alias].public().sec1().to_vec())
    }

    fn sign(&self, alias: String, message: Vec<u8>) -> Result<Vec<u8>, PlatformError> {
        let keys = lock(&self.keys);
        let id = keys.get(&alias).ok_or_else(|| failed("no such key"))?;
        let sig = id.try_sign(&message).map_err(|e| failed(e.to_string()))?;
        self.signs.fetch_add(1, Ordering::SeqCst);
        Ok(fixed_to_der(&sig))
    }

    fn delete_key(&self, alias: String) -> Result<(), PlatformError> {
        lock(&self.keys).remove(&alias);
        Ok(())
    }

    fn hardware_level(&self, alias: String) -> HardwareLevel {
        let _ = alias;
        HardwareLevel::Software
    }
}

// --------------------------------------------------------------- key store

/// [`PlatformKeyStore`] in memory.
#[derive(Default)]
pub struct MemoryKeyStore {
    entries: Mutex<BTreeMap<(String, String), String>>,
}

impl MemoryKeyStore {
    /// Whether any value contains `needle` (E9: a secret stored nowhere
    /// else).
    #[must_use]
    pub fn contains_value(&self, needle: &str) -> bool {
        lock(&self.entries).values().any(|v| v.contains(needle))
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl PlatformKeyStore for MemoryKeyStore {
    fn get(&self, service: String, name: String) -> Result<Option<String>, PlatformError> {
        Ok(lock(&self.entries).get(&(service, name)).cloned())
    }

    fn set(&self, service: String, name: String, value: String) -> Result<(), PlatformError> {
        lock(&self.entries).insert((service, name), value);
        Ok(())
    }

    fn delete(&self, service: String, name: String) -> Result<(), PlatformError> {
        lock(&self.entries).remove(&(service, name));
        Ok(())
    }

    fn purge(&self, service: String) -> Result<u32, PlatformError> {
        let mut e = lock(&self.entries);
        let before = e.len();
        e.retain(|(s, _), _| *s != service);
        Ok(u32::try_from(before - e.len()).unwrap_or(u32::MAX))
    }
}

// ------------------------------------------------------------------- trust

/// [`PlatformTrust`] by WebPKI against the given roots (an `rcgen` test
/// CA), as a platform validates a chain for a host.
pub struct TestTrust {
    verifier: Option<Arc<WebPkiServerVerifier>>,
}

impl TestTrust {
    /// Trusts exactly `roots` (DER).
    #[must_use]
    pub fn new(roots: &[Vec<u8>]) -> Self {
        let mut store = RootCertStore::empty();
        for r in roots {
            let _ = store.add(CertificateDer::from(r.clone()));
        }
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider)
            .build()
            .ok();
        Self { verifier }
    }
}

impl PlatformTrust for TestTrust {
    fn verify_chain(&self, host: String, chain: Vec<Vec<u8>>) -> Result<(), PlatformError> {
        let v = self.verifier.as_ref().ok_or_else(|| failed("no roots"))?;
        let mut certs = chain.into_iter().map(CertificateDer::from);
        let leaf = certs.next().ok_or_else(|| failed("empty chain"))?;
        let rest: Vec<CertificateDer<'static>> = certs.collect();
        let name = ServerName::try_from(host).map_err(|e| failed(e.to_string()))?;
        v.verify_server_cert(&leaf, &rest, &name, &[], UnixTime::now())
            .map(|_| ())
            .map_err(|e| failed(e.to_string()))
    }
}

// ------------------------------------------------------------------ events

/// A thread-safe list of recorded events with a wait.
pub struct Recorder<E> {
    events: Mutex<Vec<E>>,
    changed: Condvar,
}

impl<E> Default for Recorder<E> {
    fn default() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            changed: Condvar::new(),
        }
    }
}

impl<E: Clone> Recorder<E> {
    fn push(&self, e: E) {
        lock(&self.events).push(e);
        self.changed.notify_all();
    }

    /// Everything recorded so far, clearing the list.
    pub fn take(&self) -> Vec<E> {
        std::mem::take(&mut *lock(&self.events))
    }

    /// A copy of everything recorded so far.
    pub fn snapshot(&self) -> Vec<E> {
        lock(&self.events).clone()
    }

    /// Waits until an event matches `pred`; returns it.
    pub fn wait_for(&self, timeout: Duration, pred: impl Fn(&E) -> bool) -> Option<E> {
        let deadline = Instant::now() + timeout;
        let mut g = lock(&self.events);
        loop {
            if let Some(e) = g.iter().find(|e| pred(e)) {
                return Some(e.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            g = self
                .changed
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// One `CoreEvents` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    /// `on_hosts_changed`.
    HostsChanged,
    /// `on_host_alert`.
    HostAlert(String, HostAlert),
    /// `on_sync`.
    Sync(SyncInfo),
    /// `on_log`.
    Log(LogLevel, String),
}

/// [`CoreEvents`] that records.
#[derive(Default)]
pub struct RecordingCoreEvents(pub Recorder<CoreEvent>);

impl CoreEvents for RecordingCoreEvents {
    fn on_hosts_changed(&self) {
        self.0.push(CoreEvent::HostsChanged);
    }
    fn on_host_alert(&self, host: String, alert: HostAlert) {
        self.0.push(CoreEvent::HostAlert(host, alert));
    }
    fn on_sync(&self, info: SyncInfo) {
        self.0.push(CoreEvent::Sync(info));
    }
    fn on_log(&self, level: LogLevel, message: String) {
        self.0.push(CoreEvent::Log(level, message));
    }
}

/// One `TerminalEvents` call.
#[derive(Clone, Debug, PartialEq)]
pub enum TerminalEvent {
    /// `on_state`.
    State(ConnState),
    /// `on_layout`.
    Layout(LayoutSummary),
    /// `on_title`.
    Title(String),
    /// `on_bell`.
    Bell,
    /// `on_cursor`.
    Cursor(Rect),
    /// `on_selection`.
    Selection(Option<SelectionInfo>),
    /// `on_clipboard`.
    Clipboard(ClipboardRequest),
    /// `on_prompt`.
    Prompt(PromptInfo),
    /// `on_ended`.
    Ended(String),
}

/// [`TerminalEvents`] that records.
#[derive(Default)]
pub struct RecordingTerminalEvents(pub Recorder<TerminalEvent>);

impl TerminalEvents for RecordingTerminalEvents {
    fn on_state(&self, state: ConnState) {
        self.0.push(TerminalEvent::State(state));
    }
    fn on_layout(&self, layout: LayoutSummary) {
        self.0.push(TerminalEvent::Layout(layout));
    }
    fn on_title(&self, title: String) {
        self.0.push(TerminalEvent::Title(title));
    }
    fn on_bell(&self) {
        self.0.push(TerminalEvent::Bell);
    }
    fn on_cursor(&self, rect: Rect) {
        self.0.push(TerminalEvent::Cursor(rect));
    }
    fn on_selection(&self, selection: Option<SelectionInfo>) {
        self.0.push(TerminalEvent::Selection(selection));
    }
    fn on_clipboard(&self, request: ClipboardRequest) {
        self.0.push(TerminalEvent::Clipboard(request));
    }
    fn on_prompt(&self, prompt: PromptInfo) {
        self.0.push(TerminalEvent::Prompt(prompt));
    }
    fn on_ended(&self, reason: String) {
        self.0.push(TerminalEvent::Ended(reason));
    }
}

/// One `AgentsEvents` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentsEvent {
    /// `on_sessions`.
    Sessions(Vec<AgentSession>),
    /// `on_transcript`.
    Transcript(String, Vec<TranscriptEntry>, bool),
    /// `on_permission`.
    Permission(PermissionRequest),
    /// `on_permission_closed`.
    PermissionClosed(String, PermissionOutcome),
    /// `on_result`.
    Result(String, bool, String),
    /// `on_closed`.
    Closed(String),
}

/// [`AgentsEvents`] that records.
#[derive(Default)]
pub struct RecordingAgentsEvents(pub Recorder<AgentsEvent>);

impl AgentsEvents for RecordingAgentsEvents {
    fn on_sessions(&self, sessions: Vec<AgentSession>) {
        self.0.push(AgentsEvent::Sessions(sessions));
    }
    fn on_transcript(&self, agent_session: String, entries: Vec<TranscriptEntry>, more: bool) {
        self.0
            .push(AgentsEvent::Transcript(agent_session, entries, more));
    }
    fn on_permission(&self, request: PermissionRequest) {
        self.0.push(AgentsEvent::Permission(request));
    }
    fn on_permission_closed(&self, id: String, outcome: PermissionOutcome) {
        self.0.push(AgentsEvent::PermissionClosed(id, outcome));
    }
    fn on_result(&self, op: String, ok: bool, message: String) {
        self.0.push(AgentsEvent::Result(op, ok, message));
    }
    fn on_closed(&self, reason: String) {
        self.0.push(AgentsEvent::Closed(reason));
    }
}

// ------------------------------------------------------------------- clock

/// A [`Clock`] tests move by hand (ticket renewal at 6 h, grace timers).
pub struct ManualClock {
    base: Instant,
    offset_ms: AtomicU64,
    wall_ms: u64,
}

impl ManualClock {
    /// Starts at wall-clock `wall_ms`.
    #[must_use]
    pub fn new(wall_ms: u64) -> Self {
        Self {
            base: Instant::now(),
            offset_ms: AtomicU64::new(0),
            wall_ms,
        }
    }

    /// Moves both clocks forward.
    pub fn advance(&self, d: Duration) {
        self.offset_ms.fetch_add(
            u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
            Ordering::SeqCst,
        );
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.wall_ms + self.offset_ms.load(Ordering::SeqCst)
    }

    fn now(&self) -> Instant {
        self.base + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
    }
}

/// Draws `t`'s focused pane with the software renderer and the test font
/// into a 640 x 400 image (exit test E1: the echo in a captured frame,
/// mobile spec 20.4); `None` when there is nothing to draw.
#[cfg(feature = "testing")]
#[must_use]
pub fn draw_soft(t: &crate::api::TerminalSession) -> Option<hermitty_render::Image> {
    use hermitty_render::{Backend, Image, RenderOptions, Renderer, SoftBackend, SurfaceSize};
    use hermitty_text::{FontConfig, FontSystem, Hinting, Scale};
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&hermitty_text::test_fonts::mono_record()),
    )
    .ok()?;
    let mut r = Renderer::new(
        fonts,
        RenderOptions::default(),
        SurfaceSize {
            width: 640,
            height: 400,
            scale: Scale(1.0),
        },
    );
    let src = t.inner.frame_source();
    let mut img = Image::new(1, 1);
    {
        let frame = src.draw(&mut r, SoftBackend::new().caps(), Instant::now())?;
        SoftBackend::new().draw(&frame.frame(), &mut img).ok()?;
    }
    Some(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CoreError, MobileCore};

    #[test]
    fn the_core_starts_with_the_fakes_and_stubs_answer_not_implemented() {
        let dir = std::env::temp_dir().join(format!("w0-core-{}", std::process::id()));
        let events = Arc::new(RecordingCoreEvents::default());
        let core = MobileCore::with_clock(
            config(&dir),
            Arc::new(SoftwareSigner::default()),
            Arc::new(MemoryKeyStore::default()),
            Arc::new(TestTrust::new(&[])),
            events,
            Arc::new(ManualClock::new(1_800_000_000_000)),
        )
        .unwrap();
        assert!(core.hosts().is_empty());
        assert!(core.device_fingerprint().unwrap().starts_with("SHA256:"));
        assert!(matches!(
            crate::hosts::pair(core.ctx(), "x".into()).wait(Duration::from_secs(1)),
            Err(CoreError::Invalid { .. })
        ));
        core.on_foreground();
        core.on_network_changed(crate::api::NetworkKind::Wifi);
        core.on_background();
        assert_eq!(crate::brand().product_name, hermitty_brand::PRODUCT_NAME);
        assert_eq!(
            crate::parse_pair_input("hello".into()).kind,
            crate::api::PairInputKind::Unknown
        );
        core.shutdown();
    }

    #[test]
    fn the_device_agent_is_built_once_with_the_device_key() {
        let dir = std::env::temp_dir().join(format!("w0-agent-{}", std::process::id()));
        let signer = Arc::new(SoftwareSigner::default());
        let core = MobileCore::with_clock(
            config(&dir),
            signer,
            Arc::new(MemoryKeyStore::default()),
            Arc::new(TestTrust::new(&[])),
            Arc::new(RecordingCoreEvents::default()),
            Arc::new(ManualClock::new(1_800_000_000_000)),
        )
        .unwrap();
        let a = core.ctx().agent().unwrap();
        let b = core.ctx().agent().unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        // Forgetting drops the agent: the next use makes a new one.
        core.ctx().reset_agent();
        let c = core.ctx().agent().unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
        core.shutdown();
    }

    #[test]
    fn the_memory_store_purges_one_service() {
        let s = MemoryKeyStore::default();
        s.set("a".into(), "1".into(), "x".into()).unwrap();
        s.set("a".into(), "2".into(), "secret".into()).unwrap();
        s.set("b".into(), "1".into(), "y".into()).unwrap();
        assert!(s.contains_value("secr"));
        assert_eq!(s.purge("a".into()).unwrap(), 2);
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn the_recorder_waits_and_the_clock_moves() {
        let r = RecordingCoreEvents::default();
        r.on_hosts_changed();
        assert_eq!(
            r.0.wait_for(Duration::from_millis(10), |e| *e == CoreEvent::HostsChanged),
            Some(CoreEvent::HostsChanged)
        );
        assert!(
            r.0.wait_for(Duration::from_millis(5), |e| *e != CoreEvent::HostsChanged)
                .is_none()
        );
        let c = ManualClock::new(1000);
        c.advance(Duration::from_secs(6 * 3600));
        assert_eq!(c.now_ms(), 1000 + 6 * 3600 * 1000);
    }

    #[test]
    fn test_trust_refuses_a_chain_without_roots() {
        let t = TestTrust::new(&[]);
        assert!(
            t.verify_chain("example.org".into(), vec![vec![0x30]])
                .is_err()
        );
    }
}
