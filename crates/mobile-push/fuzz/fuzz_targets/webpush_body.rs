//! libFuzzer entry point for the `webpush_body` target; the body is in
//! the crate's `src/open/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_mobile_push::open::fuzz::webpush_body(data);
});
