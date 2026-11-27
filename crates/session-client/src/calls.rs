//! The control calls (session-control 4, 5): a connection that opens a
//! control attachment sends calls that each carry a number of the caller's
//! choosing, and the answers come back in any order. These two functions
//! send without waiting and receive the next message; the caller matches
//! answers to calls (the session executable's control client does).
//!
//! Token requests (`TokenMint`, `TokenList`, `TokenRevoke`) are sent the
//! same way on a connection that is not a control attachment: a mint that
//! holds the right to write waits for a person for up to a minute, longer
//! than [`crate::Timing::request`].

use std::time::Instant;

use crabitty_session_proto::Message;
use crabitty_session_proto::msg::ControlMsg;

use crate::{ClientError, Connection, phase6};

impl Connection {
    /// Sends a control call or a token request without waiting for its
    /// answer. A message whose feature the daemon did not negotiate is
    /// refused here, as is one over a cap of the protocol; neither is
    /// sent. A token in the message is overwritten once it was encoded.
    pub fn send_call(&mut self, c: ControlMsg) -> Result<(), ClientError> {
        if self.unpaired {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        let mut probe = Message::Control(c);
        let need = probe.required_feature();
        if need & !self.server.features != 0 {
            crate::secrets::wipe(&mut probe);
            return Err(ClientError::Unsupported(
                "the background session service does not offer this",
            ));
        }
        if let Err(e) = crabitty_session_proto::check_message(&probe, self.wire.decoder.limits()) {
            crate::secrets::wipe(&mut probe);
            return Err(ClientError::Protocol(e));
        }
        let Message::Control(c) = probe else {
            unreachable!("built as a control message above")
        };
        self.wire.control(c);
        Ok(())
    }

    /// The next control message from the daemon, waiting until
    /// `deadline`; `Ok(None)` when none came in time. Keep-alive pings are
    /// answered on the way. `Bye` is returned as it is (the connection is
    /// closed afterwards); the end of the transport is
    /// [`ClientError::Transport`]. Stream records and other lanes are not
    /// for a control connection and are skipped.
    pub fn next_control(&mut self, deadline: Instant) -> Result<Option<ControlMsg>, ClientError> {
        loop {
            match self.next(deadline) {
                Ok(Message::Control(m)) => {
                    if matches!(m, ControlMsg::Bye { .. }) {
                        self.wire.kill();
                    }
                    return Ok(Some(m));
                }
                Ok(_) => {}
                Err(ClientError::Timeout) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    /// Whether the transport has ended.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.wire.ended
    }
}
