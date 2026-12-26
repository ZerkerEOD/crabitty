//! libFuzzer entry point for `status`; the body is in the crate's
//! `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_gitread::fuzz::status(data);
});
