//! libFuzzer entry point for the `capture_scan` target; the body is in the
//! crate's `src/capture/mod.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_core::capture::fuzz::capture_scan(data);
});
