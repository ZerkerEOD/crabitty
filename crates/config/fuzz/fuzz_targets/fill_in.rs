//! libFuzzer entry point for the `fill_in` target; the body is
//! `tests/fill_in_fuzz_body/mod.rs`, also replayed on stable by
//! `tests/config_fuzz_replay.rs`.
#![no_main]

#[path = "../../tests/fill_in_fuzz_body/mod.rs"]
mod fill_in_fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    fill_in_fuzz_body::check(data);
});
