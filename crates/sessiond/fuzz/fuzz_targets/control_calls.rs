//! libFuzzer entry point for the `control_calls` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_sessiond::fuzz::control_calls(data);
});
