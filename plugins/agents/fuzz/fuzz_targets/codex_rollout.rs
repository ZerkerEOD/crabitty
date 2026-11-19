//! libFuzzer entry point for `codex_rollout`; the body and its invariants
//! are in `src/fuzz.rs` of the agents plugin.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_plugin_agents::fuzz::codex_rollout(data);
});
