//! The client handshake (RFC 6455 4.1, 4.2.2): request, response head
//! (capped, no redirects), `Sec-WebSocket-Accept`. Stub (WP-WS).

use std::time::Instant;

use crate::{NOT_BUILT, ReadWrite, WsError, WsStream};

pub(crate) fn client(
    _io: Box<dyn ReadWrite>,
    _host: &str,
    _path: &str,
    _headers: &[(String, String)],
    _deadline: Instant,
) -> Result<WsStream, WsError> {
    Err(WsError::Protocol(NOT_BUILT))
}
