//! libFuzzer entry point for the `terminal` target; the body and its invariants
//! are in `harness/src/terminal.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_vt_core_fuzz_harness::terminal::run(data);
});
