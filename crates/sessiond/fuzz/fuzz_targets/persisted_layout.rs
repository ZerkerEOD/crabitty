//! libFuzzer entry point for the `persisted_layout` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_sessiond::fuzz::persisted_layout(data);
});
