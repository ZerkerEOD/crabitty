//! libFuzzer entry point for the `config_file` target; the body is
//! `tests/fuzz_body/mod.rs`, also replayed on stable by
//! `tests/config_fuzz_replay.rs`.
#![no_main]

#[path = "../../tests/fuzz_body/mod.rs"]
mod fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    fuzz_body::check(data);
});
