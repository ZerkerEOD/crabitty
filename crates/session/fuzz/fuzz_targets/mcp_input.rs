//! libFuzzer entry point for the `mcp_input` target: the MCP server's line
//! reader, JSON-RPC decoder and era rules; the body is in the session
//! crate's `src/ctl/mcp/wire.rs`.
#![no_main]

#[allow(dead_code)]
#[path = "../../src/ctl/mcp/wire.rs"]
mod wire;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    wire::fuzz_mcp_input(data);
});
