//! The headless plugin host in the daemon (spec 16): lazy start, `hosts` filtering, hook ingress with pane verification, channel routing, prompts to clients; implements `msg::PluginsPort`.
//!
//! Owner: WP-PHOST (spec 26.3). WP-0 skeleton: only the fuzz body.

/// Fuzz body of `hook_payload` (spec 23.4). WP-0 skeleton: nothing yet.
#[doc(hidden)]
pub fn fuzz_hook_payload(data: &[u8]) {
    let _ = data;
}
