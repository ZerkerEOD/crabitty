//! libFuzzer entry point for the `clean` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_hoststat::fuzz::clean(data);
});
