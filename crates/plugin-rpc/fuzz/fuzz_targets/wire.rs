//! libFuzzer entry point for the `wire` target; the body and its
//! invariants are in `src/fuzz.rs` of the plugin-rpc crate.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_plugin_rpc::fuzz::wire(data);
});
