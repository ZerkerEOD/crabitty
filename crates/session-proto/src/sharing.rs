//! Sharing with other accounts of the same machine (feature `SHARING`):
//! what the daemon reports to its owner about the shared socket and about
//! the other accounts attached through it. Also who is attached to a
//! session, which the daemon tells every client of it (feature `ROSTER`).
//!
//! The owner asks with `SharingStatusRequest` over the private socket; the
//! answer is `SharingStatus`, or `SharingStatus2` to a client that also
//! negotiated `ACCOUNT_IDS` (the accounts by the system's own identifier,
//! a uid or a Windows security identifier), or `SharingStatus3` to one
//! that negotiated `SHARE_APPLIED` as well (with the digest of the list the
//! daemon applied last). Only an admin peer may ask, and a peer from
//! another account is never offered any of these bits, so none of these
//! kinds can pass on such a connection.
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order.

use serde::{Deserialize, Serialize};

use crate::ids::{ClientId, PaneId};
use crate::msg::{ClientKind, Role};

/// The bit [`crate::features::ACCOUNT_IDS`] where this build offers it:
/// everywhere (it changes only how the sharing status names accounts).
pub const ACCOUNT_IDS_OFFERED: u64 = crate::features::ACCOUNT_IDS;

/// The bit [`crate::features::SHARE_APPLIED`] where this build offers it:
/// everywhere (it adds only the digest of the applied list to the sharing
/// status).
pub const SHARE_APPLIED_OFFERED: u64 = crate::features::SHARE_APPLIED;

/// Bytes of a list digest (SHA-256; the receiver compares it, never
/// reads it).
pub const SHARE_DIGEST_LEN: usize = 32;

/// What a sharing status says of the list the daemon applied last. Not a
/// wire type: the client's reading of `SharingStatus3.applied`, and of an
/// earlier answer that does not carry it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListApplied {
    /// The answer does not say (`SharingStatus` or `SharingStatus2`: a
    /// daemon without `SHARE_APPLIED`).
    Unknown,
    /// The daemon has not applied a list since it started.
    Nothing,
    /// The digest of the list it applied last (the configuration crate's
    /// `sharing::list_digest` of its entries).
    Digest([u8; SHARE_DIGEST_LEN]),
}

impl ListApplied {
    /// The reading of `SharingStatus3.applied`.
    #[must_use]
    pub fn of(applied: Option<[u8; SHARE_DIGEST_LEN]>) -> Self {
        applied.map_or(Self::Nothing, Self::Digest)
    }
}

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
/// Most bytes of `ShareAccountId::Sid`. A security identifier in text form
/// is at most `S-1-`, a 48-bit authority and 15 sub-authorities of 32 bits
/// (184 bytes with their dashes).
pub const SHARE_SID_MAX: usize = 192;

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

/// An account as the system names it (feature `ACCOUNT_IDS`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ShareAccountId {
    /// A Unix account's uid. Root, which no list holds, is `Uid(0)` on
    /// every system (on Windows an elevated administrator or SYSTEM).
    Uid(u32),
    /// A Windows account's security identifier in text form (`S-1-…`, at
    /// most [`SHARE_SID_MAX`] bytes, digits and dashes after `S-`).
    Sid(String),
}

/// One account the daemon admits now, by the system's own identifier
/// (`SharingStatus2`, feature `ACCOUNT_IDS`); otherwise as [`ShareAccount`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShareAccountById {
    /// The account.
    pub id: ShareAccountId,
    /// Its connections past their hello, attached or not.
    pub connections: u16,
    /// Its attachments (at most [`SHARE_ATTACHED_MAX`]).
    pub attached: Vec<ShareAttachment>,
}

impl From<ShareAccount> for ShareAccountById {
    /// An account of the earlier answer, which names accounts by uid.
    fn from(a: ShareAccount) -> Self {
        Self {
            id: ShareAccountId::Uid(a.uid),
            connections: a.connections,
            attached: a.attached,
        }
    }
}

/// Whether `s` has the text form of a security identifier as far as the
/// wire cares: `S-`, then digits and dashes only, at most
/// [`SHARE_SID_MAX`] bytes. What it names is the receiver's to look up.
#[must_use]
pub fn sid_text_ok(s: &str) -> bool {
    s.len() <= SHARE_SID_MAX
        && s.strip_prefix("S-").is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        })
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

// ------------------------------------------------------------------ roster

/// Most entries of `Roster.entries` (the clients of one session that a
/// roster can name: 16 of the owner's and 8 of other accounts).
pub const ROSTER_ENTRIES_MAX: usize = 24;
/// Most bytes of `RosterEntry.label`.
pub const ROSTER_LABEL_MAX: usize = 64;
/// Most bytes of a whole `Roster` body. The caps above keep every roster
/// below it; it is stated so that a later change of them is checked.
pub const ROSTER_BYTES_MAX: usize = 4096;

/// Who is behind one attachment of a roster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RosterWho {
    /// The daemon's own account, on this machine or over SSH.
    Owner,
    /// A paired device of the owner.
    Device,
    /// Another account of the same machine, through the shared socket.
    Account,
}

/// One attachment of a session, as the daemon tells its clients who is
/// there (feature `ROSTER`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RosterEntry {
    /// The attachment's client id.
    pub client: ClientId,
    /// This entry is the receiving client itself.
    pub me: bool,
    /// Who it is.
    pub who: RosterWho,
    /// A name to show for it (at most [`ROSTER_LABEL_MAX`] bytes; text of
    /// another party, sanitised by the daemon and again by the client).
    pub label: String,
    /// The kind of client.
    pub kind: ClientKind,
    /// The attachment's role.
    pub role: Role,
    /// The pane its keys go to while its window has focus; `None` while
    /// its window does not.
    pub focused: Option<PaneId>,
    /// Input came from it within the last two to four seconds. Nothing
    /// finer is sent.
    pub typing: bool,
}
