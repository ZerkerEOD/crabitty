//! Phase 7 additions (`docs/specs/mobile.md` 18.1, 18.4): the notice sink
//! a phone sets on its connections, `DeviceLeave`, and plugin channels on a
//! connection without an attachment (feature bit 13).
//!
//! Signatures fixed by W0; CLIENT7 fills the bodies (the notice sink in
//! the link, `open_channel` over the wire). Until then the sink is ignored
//! (the desktop behaviour: notices are dropped by the link) and
//! `open_channel` answers `ClientError::Unsupported`. The `KnownDaemons`
//! wrapper (kinds 0xB3, 0xB4) is added with those kinds, elsewhere.

use std::sync::Arc;
use std::time::Duration;

use hermitty_session_proto::msg::ControlMsg;

use crate::phase6::{DaemonNotice, RequestError};
use crate::{ClientError, Connection};

/// What the link does after a notice (18.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeReply {
    /// Nothing to answer.
    Continue,
    /// Send `RotationAck { next_key_id }`.
    Ack {
        /// The verified next key's id.
        next_key_id: [u8; 16],
    },
    /// End the link for good.
    Close,
}

/// Receives the `DaemonRotation` and `NotifyEpoch` notices of a
/// connection and its link (18.4). Called on the link's worker thread;
/// must not block for long.
pub trait NoticeSink: Send + Sync {
    /// One notice.
    fn notice(&self, n: DaemonNotice) -> NoticeReply;
}

/// A plugin channel on a connection without an attachment (18.1).
#[derive(Debug)]
pub struct UnattachedChannel {
    _private: (),
}

impl UnattachedChannel {
    /// Sends one channel message.
    pub fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        let _ = data;
        Err(ClientError::Unsupported(
            "unattached channels (not built yet)",
        ))
    }

    /// The next message, waiting at most `timeout`; `Ok(None)` on timeout.
    pub fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ClientError> {
        let _ = timeout;
        Err(ClientError::Unsupported(
            "unattached channels (not built yet)",
        ))
    }

    /// Closes the channel.
    pub fn close(self) {}
}

impl Connection {
    /// Delivers `DaemonRotation` and `NotifyEpoch` to `sink` instead of
    /// dropping them; without a sink nothing changes (18.4).
    pub fn set_notice_sink(&mut self, sink: Arc<dyn NoticeSink>) {
        let _ = sink;
    }

    /// `DeviceLeave` (18.2; `DEVICES`; a paired TLS or broker peer, for
    /// itself): the daemon answers `Done` and closes the connection.
    pub fn device_leave(&mut self) -> Result<(), RequestError> {
        self.done(ControlMsg::DeviceLeave)
    }

    /// Opens plugin channel `name` of `plugin` before or without an
    /// attachment (18.1; needs feature `CHANNELS_UNATTACHED`).
    pub fn open_channel(
        &mut self,
        plugin: &str,
        name: &str,
    ) -> Result<UnattachedChannel, ClientError> {
        let _ = (plugin, name);
        Err(ClientError::Unsupported(
            "unattached channels (not built yet)",
        ))
    }
}
