//! libFuzzer entry point for the `parser` target; the body and its invariants
//! are in `harness/src/parser.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_vt_core_fuzz_harness::parser::run(data);
});
