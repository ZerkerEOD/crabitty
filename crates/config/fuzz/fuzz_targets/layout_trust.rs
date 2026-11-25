//! libFuzzer entry point for the `layout_trust` target; the body is
//! `tests/trust_fuzz_body/mod.rs`, also replayed on stable by
//! `tests/trust_fuzz_replay.rs`.
#![no_main]

#[path = "../../tests/trust_fuzz_body/mod.rs"]
mod trust_fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    trust_fuzz_body::check(data);
});
