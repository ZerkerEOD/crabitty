//! libFuzzer entry point for the `restore_display` target; the body and its
//! invariants are in `harness/src/restore_display.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_vt_core_fuzz_harness::restore_display::run(data);
});
