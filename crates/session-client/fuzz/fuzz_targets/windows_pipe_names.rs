//! libFuzzer entry point for the `windows_pipe_names` target; the body is
//! the crate's `tests/pipe_names_fuzz_body/mod.rs`, also replayed on
//! stable by `tests/fuzz_replay.rs`. The parser is plain text and compiled
//! on every system, so the target runs on Linux.
#![no_main]

#[path = "../../tests/pipe_names_fuzz_body/mod.rs"]
mod pipe_names_fuzz_body;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    pipe_names_fuzz_body::check(data);
});
