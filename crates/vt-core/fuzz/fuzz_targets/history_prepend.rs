//! libFuzzer entry point for the `history_prepend` target; the body and its
//! invariants are in `harness/src/history_prepend.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_vt_core_fuzz_harness::history_prepend::run(data);
});
