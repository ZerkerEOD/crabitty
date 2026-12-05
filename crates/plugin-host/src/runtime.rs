//! The component runtime (spec 4.5, 4.6).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Epoch tick: the granularity of call deadlines.
pub const EPOCH_TICK: Duration = Duration::from_millis(10);
/// Default per-call deadline (`plugins.call_timeout_ms`).
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_millis(1000);
/// Deadline of `activate` and `deactivate` (more work on first call).
pub const LIFECYCLE_TIMEOUT: Duration = Duration::from_millis(3000);
/// Default linear-memory limit per plugin (`plugins.memory_limit_mb`).
pub const DEFAULT_MEMORY: usize = 64 << 20;
/// Tables and their elements per store.
pub const MAX_TABLE_ELEMENTS: usize = 100_000;
/// Instances per store (a component instantiates a few core instances).
pub const MAX_INSTANCES: usize = 32;
/// Tables per store.
pub const MAX_TABLES: usize = 32;
/// Linear memories per store.
pub const MAX_MEMORIES: usize = 8;

/// Per-plugin limits, from the config capped by the host (spec 4.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Linear memory in bytes.
    pub memory: usize,
    /// Per-call deadline.
    pub call_timeout: Duration,
    /// Host-call rate for UI and log calls, per second.
    pub calls_per_second: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory: DEFAULT_MEMORY,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            calls_per_second: crate::limits::UI_CALLS_PER_SECOND,
        }
    }
}

impl Limits {
    /// From `[plugins]`, then lowered (never raised) by the manifest's
    /// `[limits]` request.
    pub fn from_config(
        cfg: &crabitty_config::model::Plugins,
        req: &crabitty_plugin_api::manifest::LimitsRequest,
    ) -> Self {
        let mut l = Self {
            memory: (cfg.memory_limit_mb as usize) << 20,
            call_timeout: Duration::from_millis(u64::from(cfg.call_timeout_ms)),
            ..Self::default()
        };
        if let Some(m) = req.memory_mb {
            l.memory = l.memory.min((m as usize) << 20);
        }
        if let Some(t) = req.call_timeout_ms {
            l.call_timeout = l.call_timeout.min(Duration::from_millis(u64::from(t)));
        }
        l
    }

    /// Epoch ticks for one call.
    pub fn deadline_ticks(&self) -> u64 {
        ticks(self.call_timeout)
    }
}

/// Epoch ticks covering `d` (at least one).
pub fn ticks(d: Duration) -> u64 {
    (d.as_millis() / EPOCH_TICK.as_millis()).max(1) as u64
}

/// The engine configuration. The compiler in the plugin tool
/// must use exactly this configuration, or precompiled components do not
/// load (wasmtime checks its own header on load).
pub fn engine_config() -> wasmtime::Config {
    let mut c = wasmtime::Config::new();
    c.wasm_component_model(true);
    c.epoch_interruption(true);
    // Deterministic metering is not needed; epochs are cheaper (ADR 0102).
    c.consume_fuel(false);
    c
}

/// The wasmtime version pinned in this crate's manifest (a test checks
/// they agree).
pub const WASMTIME_VERSION: &str = "48.0.11";

/// Describes [`engine_config`]; change it whenever the configuration
/// changes, so old AOT artefacts are not even tried.
pub const ENGINE_CONFIG_ID: &str = "component-model,epoch,no-fuel";

/// The AOT cache fingerprint: wasmtime version, engine configuration and
/// target. wasmtime's own `precompile_compatibility_hash` exists only with
/// a compiler linked, which the GUI does not have; wasmtime still checks
/// its header on load and refuses a mismatch, so this key only avoids
/// trying artefacts that cannot load. FNV-1a, stable across builds.
pub fn fingerprint() -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [
        WASMTIME_VERSION,
        ENGINE_CONFIG_ID,
        std::env::consts::ARCH,
        std::env::consts::OS,
    ] {
        for b in part.bytes().chain(std::iter::once(0)) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Increments the engine's epoch every [`EPOCH_TICK`], only while at least
/// one call is in flight (spec 3.1): with no call running its thread is
/// parked and costs nothing. Deadlines are measured in ticks from the
/// call's start, so time the ticker spends parked never counts against a
/// plugin.
pub struct EpochTicker {
    in_flight: AtomicUsize,
    thread: Mutex<Option<std::thread::Thread>>,
    stop: AtomicBool,
    ticks: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for EpochTicker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochTicker")
            .field("in_flight", &self.in_flight())
            .finish_non_exhaustive()
    }
}

impl EpochTicker {
    fn start(engine: wasmtime::Engine) -> Arc<Self> {
        let t = Arc::new(Self {
            in_flight: AtomicUsize::new(0),
            thread: Mutex::new(None),
            stop: AtomicBool::new(false),
            ticks: std::sync::atomic::AtomicU64::new(0),
        });
        // The thread holds a weak reference so dropping the runtime stops
        // it.
        let weak = Arc::downgrade(&t);
        let handle = std::thread::Builder::new()
            .name("plugin-epoch".into())
            .spawn(move || {
                loop {
                    let Some(me) = weak.upgrade() else { return };
                    if me.stop.load(Ordering::Acquire) {
                        return;
                    }
                    if me.in_flight.load(Ordering::Acquire) == 0 {
                        drop(me);
                        std::thread::park();
                        continue;
                    }
                    drop(me);
                    std::thread::sleep(EPOCH_TICK);
                    engine.increment_epoch();
                    if let Some(me) = weak.upgrade() {
                        me.ticks.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        if let Ok(h) = handle {
            *t.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(h.thread().clone());
        }
        t
    }

    /// A call starts; the returned guard ends it.
    pub fn enter(self: &Arc<Self>) -> TickGuard {
        if self.in_flight.fetch_add(1, Ordering::AcqRel) == 0 {
            self.unpark();
        }
        TickGuard(self.clone())
    }

    fn unpark(&self) {
        if let Some(t) = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            t.unpark();
        }
    }

    /// Calls in flight now.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Ticks so far (for the power-profile measurement: no ticks while
    /// nothing runs).
    pub fn ticks(&self) -> u64 {
        self.ticks.load(Ordering::Relaxed)
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.unpark();
    }
}

/// Ends a call for the [`EpochTicker`] when dropped.
#[derive(Debug)]
pub struct TickGuard(Arc<EpochTicker>);

impl Drop for TickGuard {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One engine per process, created on the host thread after the first
/// frame (lazily, at the first activation), with its epoch ticker and the
/// linker of API v1.
pub struct Runtime {
    engine: wasmtime::Engine,
    ticker: Arc<EpochTicker>,
    linker: OnceLock<Arc<wasmtime::component::Linker<crate::ctx::PluginCtx>>>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime").finish_non_exhaustive()
    }
}

/// Why the runtime is not available.
#[derive(Debug)]
pub enum RuntimeError {
    /// Asked for before the first frame.
    BeforeFirstFrame,
    /// wasmtime refused the configuration.
    Engine(String),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeFirstFrame => f.write_str("the plugin runtime waits for the first frame"),
            Self::Engine(m) => write!(f, "plugin runtime: {m}"),
        }
    }
}

impl Runtime {
    /// Creates the engine. Refuses before the first frame (spec 4.1) and
    /// records the `plugin_runtime_ready` trace mark.
    pub fn new() -> Result<Self, RuntimeError> {
        Self::for_mode(crate::bridge::HostMode::Gui)
    }

    /// Creates the engine for a host of `mode`: the GUI's waits for the
    /// first frame; the session daemon's has no such gate (remote-sessions
    /// spec 16.1) and is created at its first component activation.
    pub fn for_mode(mode: crate::bridge::HostMode) -> Result<Self, RuntimeError> {
        if mode == crate::bridge::HostMode::Gui && !crabitty_core::trace::first_frame_presented() {
            return Err(RuntimeError::BeforeFirstFrame);
        }
        let engine = wasmtime::Engine::new(&engine_config())
            .map_err(|e| RuntimeError::Engine(e.to_string()))?;
        let ticker = EpochTicker::start(engine.clone());
        crabitty_core::trace::mark_once("plugin_runtime_ready");
        Ok(Self {
            engine,
            ticker,
            linker: OnceLock::new(),
        })
    }

    /// The engine.
    pub fn engine(&self) -> &wasmtime::Engine {
        &self.engine
    }

    /// The epoch ticker.
    pub fn ticker(&self) -> &Arc<EpochTicker> {
        &self.ticker
    }

    /// The linker of API v1 with every host interface of the `plugin`
    /// world and the WASI shim (built once, spec 4.5).
    pub fn linker(
        &self,
    ) -> Result<Arc<wasmtime::component::Linker<crate::ctx::PluginCtx>>, RuntimeError> {
        if let Some(l) = self.linker.get() {
            return Ok(l.clone());
        }
        let l = Arc::new(
            crate::ctx::build_linker(&self.engine)
                .map_err(|e| RuntimeError::Engine(e.to_string()))?,
        );
        Ok(self.linker.get_or_init(|| l).clone())
    }

    /// The fingerprint the AOT cache is keyed by (see [`fingerprint`]).
    pub fn fingerprint(&self) -> u64 {
        fingerprint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_version_matches_the_manifest() {
        let manifest = include_str!("../Cargo.toml");
        assert!(
            manifest.contains(&format!("wasmtime = {{ version = \"={WASMTIME_VERSION}\"")),
            "update WASMTIME_VERSION with the wasmtime pin"
        );
        assert_eq!(fingerprint(), fingerprint());
    }

    #[test]
    fn limits_only_go_down() {
        let cfg = crabitty_config::model::Plugins::default();
        let mut req = crabitty_plugin_api::manifest::LimitsRequest::default();
        assert_eq!(Limits::from_config(&cfg, &req).memory, 64 << 20);
        req.memory_mb = Some(16);
        req.call_timeout_ms = Some(60_000);
        let l = Limits::from_config(&cfg, &req);
        assert_eq!(l.memory, 16 << 20);
        assert_eq!(l.call_timeout, Duration::from_millis(1000));
        assert_eq!(l.deadline_ticks(), 100);
    }
}
