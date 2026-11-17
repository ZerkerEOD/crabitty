//! libFuzzer entry point for the `plain_response` target; the body is
//! `plain_http::fuzz_check` in `src/net_fetch/plain_http.rs` (also replayed
//! on stable by `tests/plain_http_fuzz_replay.rs`).
#![no_main]

#[path = "../../src/net_fetch/plain_http.rs"]
mod plain_http;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    plain_http::fuzz_check(data);
});
