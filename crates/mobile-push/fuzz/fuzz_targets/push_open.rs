//! libFuzzer entry point for the `push_open` target; the body is in the
//! crate's `src/open/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_mobile_push::open::fuzz::push_open(data);
});
