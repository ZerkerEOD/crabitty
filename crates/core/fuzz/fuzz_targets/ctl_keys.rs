//! libFuzzer entry point for the `ctl_keys` target; the body is in the
//! crate's `src/launch/keys.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_core::launch::keys::fuzz::ctl_keys(data);
});
