//! libFuzzer entry point for the `ws_frames` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_ws::fuzz::ws_frames(data);
});
