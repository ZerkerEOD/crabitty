//! libFuzzer entry point for the `token_text` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_session_proto::fuzz::token_text(data);
});
