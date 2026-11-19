//! libFuzzer entry point for the `event_json` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_notify::fuzz::event_json(data);
});
