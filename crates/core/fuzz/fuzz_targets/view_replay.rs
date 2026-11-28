//! libFuzzer entry point for the `view_replay` target; the body is in the
//! crate's `src/views/mod.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_core::views::fuzz::view_replay(data);
});
