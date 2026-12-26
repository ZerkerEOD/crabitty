//! libFuzzer entry point for `dot_git_file`; the body is in the crate's
//! `src/fuzz.rs`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_gitread::fuzz::dot_git_file(data);
});
