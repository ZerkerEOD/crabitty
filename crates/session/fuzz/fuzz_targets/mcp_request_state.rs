//! libFuzzer entry point for the `mcp_request_state` target: the MCP
//! server's `requestState`; the body is in the session crate's
//! `src/ctl/mcp/state.rs`.
#![no_main]

#[allow(dead_code)]
#[path = "../../src/ctl/mcp/state.rs"]
mod state;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    state::fuzz_request_state(data);
});
