//! libFuzzer entry point for the `grid_ops` target; the body and its invariants
//! are in `harness/src/grid_ops.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_vt_core_fuzz_harness::grid_ops::run(data);
});
