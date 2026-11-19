//! libFuzzer entry point for the `qr_input` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_qr::fuzz::qr_input(data);
});
