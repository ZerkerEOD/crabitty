//! libFuzzer entry point for the `grant_token` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_grant::fuzz::grant_token(data);
});
