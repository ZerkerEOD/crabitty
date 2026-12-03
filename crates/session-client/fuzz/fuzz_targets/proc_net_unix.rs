//! libFuzzer entry point for the `proc_net_unix` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_session_client::fuzz::proc_net_unix(data);
});
