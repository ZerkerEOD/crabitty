//! libFuzzer entry point for the `echo_ledger` target; the body is the
//! crate's `tests/echo_fuzz_body/mod.rs`, also replayed on stable by
//! `tests/fuzz_replay.rs`.
#![no_main]

#[path = "../../tests/echo_fuzz_body/mod.rs"]
mod echo_fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    echo_fuzz_body::check(data);
});
