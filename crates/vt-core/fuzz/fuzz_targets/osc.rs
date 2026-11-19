//! libFuzzer entry point for the `osc` target; the body and its invariants
//! are in `harness/src/osc.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_vt_core_fuzz_harness::osc::run(data);
});
