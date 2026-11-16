//! The component runtime (spec 4.5, 4.6).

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
            calls_per_second: 200,
        }
    }
}

impl Limits {
    /// From `[plugins]`, then lowered (never raised) by the manifest's
    /// `[limits]` request.
    pub fn from_config(
        cfg: &hermitty_config::model::Plugins,
        req: &hermitty_plugin_api::manifest::LimitsRequest,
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
        (self.call_timeout.as_millis() / EPOCH_TICK.as_millis()).max(1) as u64
    }
}

/// The engine configuration. The compiler in the plugin tool
/// must use exactly this configuration, or precompiled components do not
/// load (wasmtime checks `precompile_compatibility_hash`).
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
pub const WASMTIME_VERSION: &str = "48.0.8";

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

/// One engine per process, created on the host thread after the first
/// frame.
pub struct Runtime {
    engine: wasmtime::Engine,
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

impl Runtime {
    /// Creates the engine. Refuses before the first frame (spec 4.1) and
    /// records the `plugin_runtime_ready` trace mark.
    pub fn new() -> Result<Self, RuntimeError> {
        if !hermitty_core::trace::first_frame_presented() {
            return Err(RuntimeError::BeforeFirstFrame);
        }
        let engine = wasmtime::Engine::new(&engine_config())
            .map_err(|e| RuntimeError::Engine(e.to_string()))?;
        hermitty_core::trace::mark_once("plugin_runtime_ready");
        Ok(Self { engine })
    }

    /// The engine.
    pub fn engine(&self) -> &wasmtime::Engine {
        &self.engine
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
        let cfg = hermitty_config::model::Plugins::default();
        let mut req = hermitty_plugin_api::manifest::LimitsRequest::default();
        assert_eq!(Limits::from_config(&cfg, &req).memory, 64 << 20);
        req.memory_mb = Some(16);
        req.call_timeout_ms = Some(60_000);
        let l = Limits::from_config(&cfg, &req);
        assert_eq!(l.memory, 16 << 20);
        assert_eq!(l.call_timeout, Duration::from_millis(1000));
        assert_eq!(l.deadline_ticks(), 100);
    }
}
