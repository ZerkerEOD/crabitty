//! libFuzzer entry point for the `mobile_state_files` target; the body is
//! in the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_mobile_core::fuzz::mobile_state_files(data);
});
