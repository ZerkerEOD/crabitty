//! libFuzzer entry point for `hook_json`; the body and its invariants are
//! in `src/fuzz.rs` of the agents plugin.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_plugin_agents::fuzz::hook_json(data);
});
