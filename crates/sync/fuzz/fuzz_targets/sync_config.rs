//! libFuzzer entry point for the `sync_config` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_sync::fuzz::sync_config(data);
});
