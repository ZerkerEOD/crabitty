//! Sharing with other accounts of the same machine (feature `SHARING`):
//! what the daemon reports to its owner about the shared socket and about
//! the other accounts attached through it.
//!
//! The owner asks with `SharingStatusRequest` over the private socket; the
//! answer is `SharingStatus`. Only an admin peer may ask, and a peer from
//! another account is never offered the bit, so neither kind can pass on
//! such a connection.
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order.

use serde::{Deserialize, Serialize};

use crate::msg::Role;

/// Most entries of `SharingStatus.accounts` (the list's own limit).
pub const SHARE_ACCOUNTS_MAX: usize = 32;
/// Most entries of `ShareAccount.attached`.
pub const SHARE_ATTACHED_MAX: usize = 16;
/// Most bytes of `ShareSocket::Listening.path`.
pub const SHARE_PATH_MAX: usize = 1024;
/// Most bytes of `ShareSocket::Failed.reason`.
pub const SHARE_REASON_MAX: usize = 256;
/// Most bytes of `ShareAttachment.session` (a session name).
pub const SHARE_SESSION_MAX: usize = 64;

/// The shared socket as the daemon has it now.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShareSocket {
    /// No socket: no entry of the list admits an account.
    Off,
    /// Listening at this path.
    Listening {
        /// The socket's path (at most [`SHARE_PATH_MAX`] bytes).
        path: String,
    },
    /// The socket could not be made; sharing is unavailable until the list
    /// changes or the daemon starts again.
    Failed {
        /// Why (at most [`SHARE_REASON_MAX`] bytes).
        reason: String,
    },
}

/// One account the daemon admits now, by its uid.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShareAccount {
    /// The account's uid.
    pub uid: u32,
    /// Its connections past their hello, attached or not.
    pub connections: u16,
    /// Its attachments (at most [`SHARE_ATTACHED_MAX`]).
    pub attached: Vec<ShareAttachment>,
}

/// One attachment of another account.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShareAttachment {
    /// The session's name (at most [`SHARE_SESSION_MAX`] bytes).
    pub session: String,
    /// The attachment's role.
    pub role: Role,
    /// The connecting process, as the kernel gave it at connect time
    /// (shown to the owner, never a decision input).
    pub pid: Option<u32>,
    /// When it attached (daemon wall clock, ms since the Unix epoch).
    pub since_ms: u64,
}
