//! libFuzzer entry point for the `outer_input` target; the body is in
//! the crate's `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_tui::fuzz::outer_input(data);
});
