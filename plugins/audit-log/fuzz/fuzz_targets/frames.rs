//! libFuzzer entry point for the `frames` target; the body and its
//! invariants are in `src/fuzz.rs` of the audit-log crate.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_plugin_audit_log::fuzz::frames(data);
});
