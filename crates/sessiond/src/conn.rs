//! Per-connection reader and scheduler threads (spec 3.3, 6.2): the bridge preamble, lane priority, fragment bounds, input routed past the actor.
//!
//! Owner: WP-STREAM (spec 26.3). WP-0 skeleton: only the fuzz body.

/// Fuzz body of `bridge_preamble` (spec 23.4): the connection's first
/// bytes. WP-0 skeleton: the preamble codec alone.
#[doc(hidden)]
pub fn fuzz_bridge_preamble(data: &[u8]) {
    use hermitty_session_transport::preamble::{PREAMBLE_LEN, parse};
    if let Ok(b) = <&[u8; PREAMBLE_LEN]>::try_from(data) {
        let _ = parse(b);
    }
}
