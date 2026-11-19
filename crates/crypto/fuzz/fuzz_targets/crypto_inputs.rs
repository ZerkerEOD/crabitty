//! libFuzzer entry point for the `crypto_inputs` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_crypto::fuzz::crypto_inputs(data);
});
