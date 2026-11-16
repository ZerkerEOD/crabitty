//! libFuzzer entry point for the `graphics` target; the body and its
//! invariants are in `harness/src/graphics.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_vt_core_fuzz_harness::graphics::run(data);
});
