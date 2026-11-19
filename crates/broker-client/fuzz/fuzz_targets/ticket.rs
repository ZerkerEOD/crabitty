//! libFuzzer entry point for the `ticket` target; the body is in the
//! crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_broker_client::fuzz::ticket(data);
});
