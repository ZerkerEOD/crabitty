//! libFuzzer entry point for the `host_frames` target; the body is
//! `tests/hostwire_fuzz_body/mod.rs`, also replayed on stable by
//! `tests/fuzz_replay.rs`.
#![no_main]

#[path = "../../tests/hostwire_fuzz_body/mod.rs"]
mod hostwire_fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hostwire_fuzz_body::check(data);
});
