//! libFuzzer entry point for the `placement_reply` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_placement::fuzz::placement_reply(data);
});
