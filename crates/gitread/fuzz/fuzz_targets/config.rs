//! libFuzzer entry point for `config`; the body is in the crate's
//! `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_gitread::fuzz::config(data);
});
