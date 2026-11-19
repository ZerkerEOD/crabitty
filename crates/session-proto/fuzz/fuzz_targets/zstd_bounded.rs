//! libFuzzer entry point for the `zstd_bounded` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_session_proto::fuzz::zstd_bounded(data);
});
