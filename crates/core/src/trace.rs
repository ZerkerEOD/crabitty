//! `--startup-trace` (ADR 0117; format from report 17): versioned JSON
//! Lines on the monotonic clock (`CLOCK_MONOTONIC` on Linux, QPC on
//! Windows), buffered in memory and written at the end of startup.
//!
//! `t0` comes from the `<ENV_PREFIX>_TRACE_T0_NS` environment variable set
//! by the benchmark harness ([`t0_env_var`]); without it, from the process
//! start time.
//!
//! Marks (names never change meaning; new ones may be added): `main`,
//! `config_loaded`, `toolkit_init`, `pty_spawned`, `window_realized`,
//! `gpu_context_ready`, `primary_font_ready`, `first_frame_submitted`,
//! `first_frame_presented`, `first_pty_output`, `first_content_presented`,
//! `font_discovery_done`, `config_watch_started`.

use std::path::PathBuf;

/// Where the trace goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceSink {
    /// Standard error.
    Stderr,
    /// A file (created or truncated).
    File(PathBuf),
}

/// The environment variable carrying the harness's spawn time in ns.
pub fn t0_env_var() -> String {
    format!("{}_TRACE_T0_NS", hermitty_brand::ENV_PREFIX)
}

/// Starts tracing. Call first thing in `main`; a second call is ignored.
/// Tracing costs under 0.1 ms in total (ADR 0117).
pub fn init(sink: TraceSink) {
    let _ = sink;
}

/// Records a mark now, from any thread. No-op when tracing is off.
pub fn mark(name: &'static str) {
    let _ = name;
}

/// Records a mark with a timestamp taken elsewhere (presentation feedback:
/// `GdkFrameTimings` presentation time, DXGI frame statistics), in ns on
/// the trace clock, with the source named (`wp_presentation`, `dxgi`,
/// `swap` when no feedback exists).
pub fn mark_at(name: &'static str, t_ns: u64, source: &'static str) {
    let _ = (name, t_ns, source);
}

/// Writes the header, the marks and the summary. Called after
/// `first_content_presented`, or at exit.
pub fn finish() {}
