//! libFuzzer entry point for the `outbox_segment` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_notify::fuzz::outbox_segment(data);
});
