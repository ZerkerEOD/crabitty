//! libFuzzer entry point for the `archive` target; the body is
//! `hermitty_plugin_package::archive::fuzz_check` (also replayed on stable
//! by `tests/archive_hostile.rs`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_plugin_package::archive::fuzz_check(data);
});
