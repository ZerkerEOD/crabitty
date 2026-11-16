//! libFuzzer entry point for the `history_page` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_session_proto::fuzz::history_page(data);
});
