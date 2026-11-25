//! libFuzzer entry point for the `layout_file` target; the body is
//! `tests/layout_fuzz_body/mod.rs`, also replayed on stable by
//! `tests/layout_fuzz_replay.rs`.
#![no_main]

#[path = "../../tests/layout_fuzz_body/mod.rs"]
mod layout_fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    layout_fuzz_body::check(data);
});
