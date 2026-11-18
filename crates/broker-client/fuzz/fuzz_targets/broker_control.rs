//! libFuzzer entry point for the `broker_control` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_broker_client::fuzz::broker_control(data);
});
