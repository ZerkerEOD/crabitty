//! libFuzzer entry point for the `join_wrap` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_pairing::fuzz::join_wrap(data);
});
