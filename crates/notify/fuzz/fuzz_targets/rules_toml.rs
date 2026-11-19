//! libFuzzer entry point for the `rules_toml` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_notify::fuzz::rules_toml(data);
});
