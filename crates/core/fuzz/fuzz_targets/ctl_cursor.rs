//! libFuzzer entry point for the `ctl_cursor` target; the body is in the
//! crate's `src/launch/control.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_core::launch::control::fuzz::ctl_cursor(data);
});
