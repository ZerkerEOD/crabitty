//! The daemon-side test plugin of `tests/hook_end_to_end.rs` (API 1.1).
//!
//! Hook `echo`: every call raises the bus event `plugin:<id>/x` with
//! `{"verified": <bool>, "bytes": <payload length>}`; a verified call
//! (the daemon found the caller below the named pane's shell) is answered
//! with `reply:` followed by the payload, an unverified one with no
//! decision (remote-sessions spec 16.3: never decide for an unverified
//! call).

use hermitty_plugin_sdk::hooks::{HookCall, HookReply};
use hermitty_plugin_sdk::{Plugin, bus};

struct HookTest;

impl Plugin for HookTest {
    fn on_hook(call: HookCall) -> HookReply {
        if call.hook != "echo" {
            return HookReply::None;
        }
        let data = format!(
            "{{\"verified\":{},\"bytes\":{}}}",
            call.verified,
            call.payload.len()
        );
        // The event is best effort (rate limit): the reply does not depend
        // on it.
        let _ = bus::emit("x", &data);
        if !call.verified {
            return HookReply::None;
        }
        HookReply::Done(answer(&call.args, &call.payload))
    }
}

/// Largest reply (and payload) of a hook.
const MAX: usize = 1 << 20;

/// `reply:` and the payload; for a payload over 4 KiB `reply:<length>:`
/// and its last 16 bytes (the reply stays under the cap); with the argument
/// `full`, a reply of exactly 1 MiB (`reply:` then `r` repeated).
fn answer(args: &[String], payload: &[u8]) -> Vec<u8> {
    let mut out = b"reply:".to_vec();
    if args.first().map(String::as_str) == Some("full") {
        out.resize(MAX, b'r');
    } else if payload.len() > 4096 {
        out.extend_from_slice(format!("{}:", payload.len()).as_bytes());
        out.extend_from_slice(&payload[payload.len() - 16..]);
    } else {
        out.extend_from_slice(payload);
    }
    out
}

hermitty_plugin_sdk::export!(HookTest);
