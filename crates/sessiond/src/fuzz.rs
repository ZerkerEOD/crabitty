//! Fuzz target entry points (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the stable replay test
//! `tests/fuzz_replay.rs`. Each body must never panic on any input.
//!
//! This file is the integration owner's (three wave-2 packages meet here);
//! each body lives in its owner's module: `conn` (WP-STREAM), `plugins`
//! (WP-PHOST), `persist` (WP-PERSIST).

/// The bridge preamble (WP-STREAM).
pub fn bridge_preamble(data: &[u8]) {
    crate::conn::fuzz_bridge_preamble(data);
}

/// Hook calls (WP-PHOST).
pub fn hook_payload(data: &[u8]) {
    crate::plugins::fuzz_hook_payload(data);
}

/// Persisted layout files (WP-PERSIST).
pub fn persisted_layout(data: &[u8]) {
    crate::persist::fuzz_persisted_layout(data);
}

/// Live-upgrade hand-over frames (WP-UPGRADE): the descriptor count, then
/// a frame body.
pub fn handover(data: &[u8]) {
    crate::upgrade::fuzz_handover(data);
}

/// Window hand-over frames (window-handover 12): the descriptor count,
/// then a frame body.
pub fn adopt(data: &[u8]) {
    crate::upgrade::fuzz_adopt(data);
}

/// Managed notification-rule documents (supporter-services 23.4;
/// WP-SYNCD).
pub fn managed_doc(data: &[u8]) {
    crate::managed::fuzz_managed_doc(data);
}

/// The dialler's splice frame reader (supporter-services 23.4; WP-DIAL,
/// target added at J4).
pub fn splice_frames(data: &[u8]) {
    crate::dial::fuzz_splice_frames(data);
}

/// `services.json` (supporter-services 17, 23.4; WP-SERVICES, target added
/// at J4).
pub fn services_json(data: &[u8]) {
    crate::services::store::fuzz_services_json(data);
}

/// Command records (session-control 17.1): marks in any order, output,
/// resizes and clears against a pane's ring.
pub fn command_marks(data: &[u8]) {
    crate::commands::fuzz_command_marks(data);
}

/// The control calls that wait (session-control 17.2): random calls of a
/// control connection against a pane's terminal, its changes of size and
/// resets. The waiting calls stay within their table, reads within their
/// limits, and nothing is typed without the right to write.
pub fn control_calls(data: &[u8]) {
    crate::control::calls::fuzz_control_calls(data);
}

/// The replay guard (session-control 7.2, 17.5): random served text and
/// writes. Every check stays within its cost cap, the table within its
/// size, and a write that holds a kept line as a whole is always held.
pub fn replay_guard(data: &[u8]) {
    crate::control::replay::fuzz_replay_guard(data);
}
