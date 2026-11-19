//! libFuzzer entry point for the `service_url` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_grant::fuzz::service_url(data);
});
