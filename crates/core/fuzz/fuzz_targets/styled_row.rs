//! libFuzzer entry point for the `styled_row` target; the body is in the
//! crate's `src/restore.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_core::restore::fuzz::styled_row(data);
});
