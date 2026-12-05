//! libFuzzer entry point for the `account_forms` target; the body is
//! `tests/account_fuzz_body/mod.rs`, also replayed on stable by
//! `tests/account_fuzz_replay.rs`.
#![no_main]

#[path = "../../tests/account_fuzz_body/mod.rs"]
mod account_fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    account_fuzz_body::check(data);
});
