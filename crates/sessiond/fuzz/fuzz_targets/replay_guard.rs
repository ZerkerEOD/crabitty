//! libFuzzer entry point for the `replay_guard` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_sessiond::fuzz::replay_guard(data);
});
