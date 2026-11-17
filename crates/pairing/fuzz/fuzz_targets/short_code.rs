//! libFuzzer entry point for the `short_code` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_pairing::fuzz::short_code(data);
});
