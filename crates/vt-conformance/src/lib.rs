//! Conformance rig for the VT engine (spec section 9 item 18, ADR 0101, ADR 0118).
//!
//! **Test tooling only.** This crate is `publish = false` and must never be a
//! dependency of a product crate: it pulls in `wasmtime` and an HTTP client.
//!
//! Parts:
//! - [`store`]: the pinned oracle manifest (`oracles.toml`), the user cache, and
//!   the explicit, signature-checked download.
//! - [`ghostty`]: libghostty-vt 1.0.1 as a WebAssembly module under `wasmtime`,
//!   implementing the same [`Engine`] trait as our engine.
//! - [`corpus`]: the `case.toml` + `stream.bin` corpus format (report 18).
//! - [`snapshot`]: normalised screen state read through the trait.
//! - [`diff`]: the differential runner and its report.
//! - [`expect`]: specification expectations attached to corpus cases.
//! - [`externals`]: the pinned external suites (esctest2, vttest) in the user
//!   cache; never vendored.
//! - [`pty`]: the PTY bridge that runs an external program against an engine.
//! - [`esctest`]: the esctest2 runner and its expected-failure ratchet.
//! - [`vttest`]: scripted vttest replay with golden snapshots.
//! - [`record`]: recording real programs into corpus cases.

#![forbid(unsafe_code)]

pub mod corpus;
pub mod diff;
pub mod esctest;
pub mod expect;
pub mod externals;
pub mod ghostty;
pub mod pty;
pub mod record;
pub mod snapshot;
pub mod store;
pub mod vttest;

pub use crabitty_vt_core::Engine;

/// Error type used across the rig. The rig is test tooling, so a boxed error
/// with a readable message is enough.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Which engine to build for a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineKind {
    /// [`crabitty_vt_core::NullEngine`]: accepts bytes, reports a blank grid.
    Null,
    /// The libghostty-vt WebAssembly oracle.
    Oracle,
    /// Our engine, [`crabitty_vt_core::Terminal`], configured for conformance
    /// runs (DECRQCRA enabled, as esctest2 requires).
    VtCore,
}

impl EngineKind {
    /// Parses a command-line name (`null`, `oracle`, `vt-core`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "null" => Some(Self::Null),
            "oracle" | "ghostty" => Some(Self::Oracle),
            "vt-core" => Some(Self::VtCore),
            _ => None,
        }
    }

    /// Builds a fresh engine of `size`. `Ok(None)` means the oracle is not
    /// available on this machine (callers skip or report how to fetch it).
    pub fn build(self, size: crabitty_vt_core::Size) -> Result<Option<Box<dyn Engine>>, BoxError> {
        Ok(match self {
            Self::Null => Some(Box::new(crabitty_vt_core::NullEngine::new(size))),
            Self::Oracle => {
                ghostty::GhosttyOracle::new(size)?.map(|o| Box::new(o) as Box<dyn Engine>)
            }
            Self::VtCore => Some(Box::new(crabitty_vt_core::Terminal::new(
                conformance_config(size),
            ))),
        })
    }
}

/// The engine configuration used for conformance runs: defaults, the given
/// size, and the information-disclosing reports the suites read the screen
/// through (DECRQCRA for esctest2).
pub fn conformance_config(size: crabitty_vt_core::Size) -> crabitty_vt_core::Config {
    let mut c = crabitty_vt_core::Config {
        size,
        ..crabitty_vt_core::Config::default()
    };
    c.reports.rectangle_checksum = true;
    // esctest2 reads titles back through `CSI 21 t`; off by default in the
    // engine because it lets a program read text it did not write.
    c.reports.title_report = true;
    // The oracle rig reports 10x20 pixel cells; match it so pixel-size
    // reports compare equal.
    c.cell_pixels = (10, 20);
    // The default DA2 firmware version is `CONFORMANCE_REV`, which changes
    // with every behaviour change. Pin it so recorded screens (vttest prints
    // the DA2 reply) do not need re-blessing at each bump; the default
    // string is covered by vt-core's own tests.
    c.identity.da2 = "61;0;0".into();
    c
}
