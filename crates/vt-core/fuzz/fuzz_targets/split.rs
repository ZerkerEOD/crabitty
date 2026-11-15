//! libFuzzer entry point for the `split` target; the body and its invariants
//! are in `harness/src/split.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_vt_core_fuzz_harness::split::run(data);
});
