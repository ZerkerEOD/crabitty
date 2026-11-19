//! libFuzzer entry point for the `pair_uri` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_pairing::fuzz::pair_uri(data);
});
