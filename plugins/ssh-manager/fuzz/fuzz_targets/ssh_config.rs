//! libFuzzer entry point for the `ssh_config` target; the body and its
//! invariants are in `src/fuzz.rs` of the SSH manager crate.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_plugin_ssh_manager::fuzz::input(data);
});
