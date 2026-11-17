//! libFuzzer entry point for `claude_transcript`; the body and its
//! invariants are in `src/fuzz.rs` of the agents plugin.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_plugin_agents::fuzz::claude_transcript(data);
});
