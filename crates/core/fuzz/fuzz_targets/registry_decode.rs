//! libFuzzer entry point for the `registry_decode` target; the body is in
//! the crate's `src/window_registry/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_core::window_registry::fuzz::registry_decode(data);
});
