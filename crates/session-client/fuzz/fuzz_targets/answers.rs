//! libFuzzer entry point for the `answers` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_session_client::fuzz::answers(data);
});
