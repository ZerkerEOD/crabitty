//! libFuzzer entry point for the `registry_file` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_pairing::fuzz::registry_file(data);
});
