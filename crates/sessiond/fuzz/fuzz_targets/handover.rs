//! libFuzzer entry point for the `handover` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_sessiond::fuzz::handover(data);
});
