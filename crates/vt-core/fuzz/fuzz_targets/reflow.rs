//! libFuzzer entry point for the `reflow` target; the body and its invariants
//! are in `harness/src/reflow.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_vt_core_fuzz_harness::reflow::run(data);
});
