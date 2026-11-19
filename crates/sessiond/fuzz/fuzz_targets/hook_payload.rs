//! libFuzzer entry point for the `hook_payload` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_sessiond::fuzz::hook_payload(data);
});
