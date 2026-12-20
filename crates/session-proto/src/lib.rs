//! The attach protocol of remote sessions (`docs/specs/remote-sessions.md`
//! section 6; ADR 0130, ADR 0115 as amended).
//!
//! Layering (spec 6.1): `session-client` and `sessiond` exchange
//! [`Message`]s; this crate frames them into lanes, fragments, compresses
//! and limits them; `session-transport` carries the bytes. Nothing here does
//! I/O or starts a thread.
//!
//! Without the default `codec` feature this crate is plain data: [`ids`],
//! [`intent`], [`layout`], [`msg`], [`records::append`], [`text`] and
//! [`Limits`] (what the core crate and through it the Linux launcher use).
//! With it: the frame [`Decoder`] and [`Encoder`], zstd, the [`snapshot`]
//! container, the saved-scrollback file of [`scrollback_file`] and
//! [`records::RecordReader`].
//!
//! # Ownership (spec 26)
//! Items the spec marks **complete** were written by WP-0 and stay as they
//! are unless the integration owner agrees: [`ids`], [`intent`], [`layout`]
//! (types and `validate`), [`records`], [`msg`] (every message of 6.4 with
//! its fields), [`text`], [`Limits`], [`Lane`], [`features`] and
//! [`FrameHeader`]. WP-PROTO implements the codec stubs ([`Decoder`],
//! [`Encoder`], [`snapshot`]) and writes `WIRE.md` with the kind numbers.

#![forbid(unsafe_code)]

pub mod automation;
pub mod command;
pub mod control;
pub mod host_stats;
pub mod ids;
pub mod intent;
pub mod layout;
mod limits;
pub mod move_in;
pub mod msg;
pub mod overview;
pub mod redact;
pub mod remote;
pub mod sharing;
pub mod shown;

#[cfg(feature = "codec")]
#[doc(hidden)]
pub mod fuzz;
pub mod records;
pub mod text;
pub mod token;
pub mod window_session;

#[cfg(feature = "codec")]
mod codec;
#[cfg(feature = "codec")]
pub mod scrollback_file;
#[cfg(feature = "codec")]
pub mod snapshot;

#[cfg(feature = "codec")]
pub use codec::{
    BLOB_CHUNK_MAX, Credits, Decoder, Encoder, check_message, compress_body, decompress_bounded,
    kind_of, kind_table,
};
pub use limits::Limits;
pub use msg::Message;

/// Protocol version (major, minor): `1.0-draft` until the owner freezes it
/// (spec 6.3).
pub const PROTO_VERSION: (u16, u16) = (1, 0);

/// Frame header size in bytes (spec 6.2).
pub const FRAME_HEADER_LEN: usize = 8;

/// `max_frame` before the hello exchange settles it (spec 6.2).
pub const DEFAULT_MAX_FRAME: u32 = 256 << 10;

/// Smallest `max_frame` a peer may offer (spec 6.2; the Phase 6 broker
/// transport uses it).
pub const MIN_MAX_FRAME: u32 = 64 << 10;

/// Largest `max_frame` a peer may offer (spec 6.2).
pub const MAX_MAX_FRAME: u32 = 1 << 20;

/// Bodies at most this long are never compressed (spec 6.2).
pub const COMPRESS_MIN_BYTES: usize = 1024;

/// Frame flag bit 0: the message continues in the next frame of the same
/// lane (spec 6.2).
pub const FLAG_MORE: u8 = 1 << 0;

/// Frame flag bit 1: the reassembled body is zstd-compressed (set on the
/// first fragment only; spec 6.2).
pub const FLAG_ZSTD: u8 = 1 << 1;

/// The five lanes and their send priority (spec 6.2). The discriminant is
/// the wire value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Lane {
    /// Handshake, keepalive, sessions, intents, layout, acks, requests,
    /// clipboard, notices. Priority 1 (highest).
    Control = 0,
    /// Keystrokes, mouse, paste. Priority 2.
    Input = 1,
    /// Snapshots and output records per pane. Priority 3, round-robin
    /// across panes, at most 64 KiB per turn.
    Stream = 2,
    /// History pages and image blobs. Priority 5, fragments at most 16 KiB.
    Bulk = 3,
    /// Plugin channels. Priority 4.
    Plugin = 4,
}

impl Lane {
    /// Every lane, in wire order.
    pub const ALL: [Self; 5] = [
        Self::Control,
        Self::Input,
        Self::Stream,
        Self::Bulk,
        Self::Plugin,
    ];

    /// The lane with this wire value.
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.get(usize::from(v)).copied()
    }

    /// Send priority: 1 is sent first (spec 6.2).
    #[must_use]
    pub fn priority(self) -> u8 {
        match self {
            Self::Control => 1,
            Self::Input => 2,
            Self::Stream => 3,
            Self::Plugin => 4,
            Self::Bulk => 5,
        }
    }

    /// Largest fragment body a sender puts in one frame of this lane, below
    /// the negotiated `max_frame` (spec 6.2: bulk 16 KiB, stream 64 KiB per
    /// turn).
    #[must_use]
    pub fn max_fragment(self, max_frame: u32) -> u32 {
        match self {
            Self::Bulk => max_frame.min(16 << 10),
            Self::Stream => max_frame.min(64 << 10),
            _ => max_frame,
        }
    }
}

/// Version 1 feature bits (spec 6.3). A peer may not send a message kind
/// whose feature was not negotiated.
pub mod features {
    /// Frame bodies may be zstd-compressed.
    pub const ZSTD: u64 = 1 << 0;
    /// Image sections in snapshots and image blobs.
    pub const IMAGES: u64 = 1 << 1;
    /// Plugin channels (lane 4).
    pub const PLUGIN_CHANNELS: u64 = 1 << 2;
    /// Screen mode (repeated snapshots).
    pub const SCREEN_MODE: u64 = 1 << 3;
    /// `Input.input_seq` / `Output.input_ack` are meaningful.
    pub const INPUT_ACKS: u64 = 1 << 4;
    /// `TrayPreview` messages.
    pub const TRAY_PREVIEW: u64 = 1 << 5;
    /// `Attach{view: Independent}` and `ViewMode`.
    pub const INDEPENDENT_VIEW: u64 = 1 << 6;
    /// Adopted tmux sessions are listed and attachable.
    pub const TMUX_SESSIONS: u64 = 1 << 7;
    /// `EventsSubscribe` / `EventNotice`.
    pub const EVENTS: u64 = 1 << 8;
    /// `WatchRequest` / `WatchGranted`.
    pub const RELAY_WATCH: u64 = 1 << 9;
    /// Every bit version 1 defines.
    pub const ALL_V1: u64 = (1 << 10) - 1;
    /// Phase 6 (supporter-services spec 6.4): pairing, the device registry,
    /// key rotation, `Dial`, `DaemonInfo` and the paired-device watch and
    /// push kinds.
    pub const DEVICES: u64 = 1 << 10;
    /// Phase 6: service URLs and grant deposits.
    pub const SERVICES: u64 = 1 << 11;
    /// Phase 6: sync status, the join wrap and managed rules.
    pub const SYNC: u64 = 1 << 12;
    /// Every Phase 6 bit (additive kinds only; no version-1 struct
    /// changes, spec 13.4).
    pub const PHASE6: u64 = DEVICES | SERVICES | SYNC;
    /// Phase 7 (mobile spec 18.1): `ChannelOpen` before or without an
    /// attachment; the daemon gives the connection a channel-only client
    /// slot. No new kind: it changes when `ChannelOpen` may be sent.
    pub const CHANNELS_UNATTACHED: u64 = 1 << 13;
    /// Phase 7 (supporter-services spec 10.2 as amended, mobile spec 8.2):
    /// the client acknowledges a `NotifyEpoch` with `NotifyEpochAck`; the
    /// daemon announces a `K_notify` epoch the device has not acknowledged
    /// again on each such connection and seals with the previous epoch
    /// until then. A client without the bit never receives a repeated
    /// announcement.
    pub const EPOCH_ACK: u64 = 1 << 14;
    /// Every Phase 7 bit.
    pub const PHASE7: u64 = CHANNELS_UNATTACHED | EPOCH_ACK;
    /// Window hand-over (window-handover 4): the daemon has the local
    /// endpoint through which a window of the same user on the same
    /// machine hands its running panes over to become a session. A client
    /// reads it to know whether asking is worth it. Three control kinds
    /// depend on the bit: `WhereAmI` and its answers `Here` and `Nowhere`,
    /// by which a process asks which pane it runs in.
    pub const PROMOTE: u64 = 1 << 15;
    /// The window hand-over bit where this build has the endpoint (Linux,
    /// macOS and Windows), nothing elsewhere.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub const HANDOVER: u64 = PROMOTE;
    /// The window hand-over bit where this build has the endpoint (Linux,
    /// macOS and Windows), nothing elsewhere.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub const HANDOVER: u64 = 0;
    /// Command records (session-control 5.1): `CommandsRequest`, its
    /// answer `CommandsReply` and the refusal `CallError`. A daemon that
    /// negotiated the bit also sends that client the three quiet events
    /// (`shell.prompt`, `shell.command_started`, `shell.command_ended`)
    /// when its tail asks for them; a client without the bit gets none.
    pub const COMMANDS: u64 = 1 << 16;
    /// The control calls (session-control 5.1): `ControlOpen` in place of
    /// `Attach`, the calls on a pane (`PaneSend`, `PaneCapture`,
    /// `PaneRead`, `PaneWait`, `PaneRun`) with their answers,
    /// `CallCancel`, and for attached clients the list of
    /// control attachments (`ControlNotice`) and `ControlKick`, and the
    /// tokens (`TokenMint`, `TokenMinted`, `TokenList`, `TokenListed`,
    /// `TokenRevoke`). `CallError` may be sent under this bit or under
    /// [`COMMANDS`]. A daemon whose owner turned the control calls off does
    /// not offer the bit.
    pub const CONTROL: u64 = 1 << 17;
    /// The overview (remote-sessions 28): `TreeRequest` and its answer
    /// `SessionTree` (every session the connection may list, with its
    /// tabs, panes and parked panes), and `PanePeek` and its answer
    /// `PanePeeked` (the visible screens of one pane, without attaching).
    pub const OVERVIEW: u64 = 1 << 18;
    /// Programs that drive sessions (`automation`): `ManageLayout` (close a
    /// pane, a tab or a session, add a tab or a split) and `ManageDone`,
    /// `NewSession2` and `Created2`, `ForgetDormant` and `ForgetDone`,
    /// `TreeRequest2` and `SessionTree2` (every pane with its process
    /// facts), `PaneCapture2` and `PaneCaptured2` (rows with colours and
    /// the pane's modes), `PaneInput` and `PaneInputDone` (text and named
    /// keys), and the screen stream (`ScreenWatch`, `ScreenAck`,
    /// `ScreenFrame`, `ScreenGone`, `ScreenUnwatch`). Bit 20 is
    /// [`CLIENT_ENV`], bit 21 [`PASTE`], bit 22 [`PRELUDE`]; bit 23 stays
    /// free.
    pub const AUTOMATION: u64 = 1 << 19;
    /// A window that is a session from its first frame
    /// (`window_session`): `ClientEnv` (the window's environment for the
    /// panes it asks for), `NewSessionLayout` (a session from a whole
    /// layout), `BreakTab` (a tab leaves its session) and their answer
    /// `SessionBuilt`. Never offered to a peer from another account.
    pub const CLIENT_ENV: u64 = 1 << 20;
    /// One large paste (`PanePaste`, answered `PaneSent`): a text of up to
    /// 1 MiB written to a pane as one paste, on a control attachment that
    /// may write.
    pub const PASTE: u64 = 1 << 21;
    /// A restored window as a session with what an ordinary restored
    /// window shows above each pane's prompt (`NewSessionLayout2`,
    /// answered `SessionBuilt`): its kept text and the lines about a
    /// program not started again or a folder that is gone. Never offered
    /// to a peer from another account.
    pub const PRELUDE: u64 = 1 << 22;
    /// Sharing with other accounts of the same machine: the owner asks the
    /// daemon for the state of the shared socket and for the other
    /// accounts attached (`SharingStatusRequest`, answered
    /// `SharingStatus`). Never offered to a peer from another account.
    pub const SHARING: u64 = 1 << 24;
    /// The sharing bit where this build has the shared socket (Linux and
    /// macOS) or the shared pipe (Windows), nothing elsewhere.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub const SHARE: u64 = SHARING;
    /// The sharing bit where this build has the shared socket (Linux and
    /// macOS) or the shared pipe (Windows), nothing elsewhere.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub const SHARE: u64 = 0;
    /// Who is attached to a session (`Roster`): the daemon tells every
    /// client of a session, peers from other accounts included, which
    /// attachments it has, with a name, a role, the pane each one's keys
    /// go to and a coarse mark of typing.
    pub const ROSTER: u64 = 1 << 25;
    /// The roster bit where this build has the shared socket (Linux and
    /// macOS), nothing elsewhere.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub const ROSTER_OFFERED: u64 = ROSTER;
    /// The roster bit where this build has the shared socket (Linux and
    /// macOS), nothing elsewhere.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub const ROSTER_OFFERED: u64 = 0;
    /// The which-pane question on its own (`WhereAmI` and its answers
    /// `Here` and `Nowhere`), without window hand-over: a daemon that reads
    /// the asking process's ancestry offers it. [`PROMOTE`] allows the same
    /// three kinds, so a daemon or client from before this bit still
    /// understands them; a client asks when either was negotiated.
    pub const WHERE_AM_I: u64 = 1 << 26;
    /// The which-pane bit where this build reads a process's ancestry
    /// (Linux's `/proc`, macOS's process table), nothing elsewhere.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub const WHERE_AM_I_OFFERED: u64 = WHERE_AM_I;
    /// The which-pane bit where this build reads a process's ancestry
    /// (Linux's `/proc`, macOS's process table), nothing elsewhere.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub const WHERE_AM_I_OFFERED: u64 = 0;
    /// Accounts named by the system's own identifier (a uid, or a Windows
    /// security identifier) in the sharing status: with [`SHARING`] it
    /// allows `SharingStatus2`, which the daemon sends in place of
    /// `SharingStatus` to a client that negotiated both. Offered on every
    /// system ([`crate::sharing::ACCOUNT_IDS_OFFERED`]); never offered to a
    /// peer from another account.
    pub const ACCOUNT_IDS: u64 = 1 << 27;
    /// The list the daemon applied, in the sharing status: with
    /// [`SHARING`] and [`ACCOUNT_IDS`] it allows `SharingStatus3`, which
    /// the daemon sends in place of `SharingStatus2` to a client that
    /// negotiated all three, so that a command that changed the list can
    /// tell when the daemon has taken the change. Offered on every system
    /// ([`crate::sharing::SHARE_APPLIED_OFFERED`]); never offered to a
    /// peer from another account.
    pub const SHARE_APPLIED: u64 = 1 << 28;
    /// Bring here (`move_in`): `MoveIn` (a session, a tab or a pane of the
    /// same daemon joins another session) and its answer `MovedIn`,
    /// `SessionMerged` (sent to the clients of a session that emptied into
    /// another one, before `Bye`), and `BreakPane` (a pane leaves its
    /// session and becomes a session of its own, answered `MovedIn`).
    /// Pane ids stay the same and no program is ended. Never offered to a
    /// peer from another account, as [`CLIENT_ENV`] is not.
    pub const MOVE_IN: u64 = 1 << 29;
    /// Who shows a session (`shown`): `ClientPlace` (a client says which
    /// process and window it is), `SessionShown` (every view of every
    /// session the connection may list, after each `SessionTree`), and the
    /// request to bring another client's window to the front
    /// (`RaiseView`, answered `RaiseDone`; the raised client gets
    /// `RaiseAsked`). Offered on Linux, macOS and Windows: unlike the
    /// roster it does not depend on the shared socket.
    pub const SHOWN: u64 = 1 << 30;
    /// Figures of the session's machine (`host_stats`): `StatsSubscribe`,
    /// `StatsUnsubscribe` and the samples `HostStats` (processor, load,
    /// memory, disks, battery, time since start, and the first line of
    /// commands the daemon's own configuration names).
    pub const HOST_STATS: u64 = 1 << 31;
    /// Whether the session daemon could read its config file
    /// (`ConfigWatch`, answered `ConfigState`): a connection that asked is
    /// sent `ConfigState` again whenever that changes, until it ends. The
    /// greeting cannot carry it (a struct never changes within a major
    /// version). Never offered to a peer from another account.
    pub const CONFIG_STATE: u64 = 1 << 32;
    /// Panes the terminal connects to a host with ssh (`remote`):
    /// `IntentSsh`, a new tab or a split whose program the daemon builds
    /// from the facts of a connection (the alias and the command marks
    /// asked for), and keeps with the pane as a window would. Answered
    /// `IntentResult`. And `LayoutRemotes`, the connections of the panes
    /// of the session layout sent next on the same connection, started
    /// without command marks. A window without the bit, or a daemon
    /// without it, opens such a pane with plain ssh. Never offered to a
    /// peer from another account.
    pub const REMOTE_MARKS: u64 = 1 << 33;
    /// Pane moves (`pane_moves`): the intents `PaneToTab`, `JoinPane` and
    /// `SwapPane` (a pane becomes a tab, joins another tab, or changes
    /// places with a neighbour, all inside one session), and
    /// `MoveWhat::PaneAsTab` (a pane that arrives in another session as a
    /// tab of its own) and `MoveWhat::TabAt` (a tab that lands at a place
    /// among the other session's tabs). A client sends none of them to a
    /// daemon without the bit.
    pub const PANE_MOVES: u64 = 1 << 23;
    /// What this build offers in its hello: every version-1 bit, the
    /// Phase 6 bits, the Phase 7 bits, command records, the control calls,
    /// the overview, the commands of programs that drive sessions, the
    /// window's session requests, accounts by the system's own identifier,
    /// the list the daemon applied in the sharing status, bring here, who
    /// shows a session, the figures of the session's machine, whether the
    /// daemon could read its config file, panes connected with ssh, pane
    /// moves inside a session and a pane brought in as a tab, on
    /// Linux and
    /// macOS the which-pane question and the roster, and on
    /// Linux, macOS and Windows window hand-over and sharing.
    /// `ZSTD` is
    /// offered again since the linked ruzstd is 0.9.1, which fixes
    /// RUSTSEC-2026-0344 (a decompression bomb); decompression is bounded
    /// in any case (`codec::decompress_bounded`: the kind's cap and 1:256,
    /// checked before every append).
    pub const OFFERED: u64 = ALL_V1
        | PHASE6
        | PHASE7
        | HANDOVER
        | COMMANDS
        | CONTROL
        | OVERVIEW
        | AUTOMATION
        | CLIENT_ENV
        | PASTE
        | PRELUDE
        | SHARE
        | ROSTER_OFFERED
        | WHERE_AM_I_OFFERED
        | crate::sharing::ACCOUNT_IDS_OFFERED
        | crate::sharing::SHARE_APPLIED_OFFERED
        | MOVE_IN
        | SHOWN
        | HOST_STATS
        | CONFIG_STATE
        | REMOTE_MARKS
        | PANE_MOVES;
}

/// The 8-byte frame header, little-endian (spec 6.2). Complete: parsing
/// checks the lane, the flag bits and the reserved byte; the caller checks
/// `len` against the negotiated `max_frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FrameHeader {
    /// Body bytes that follow.
    pub len: u32,
    /// Lane.
    pub lane: Lane,
    /// Message kind (numbers assigned in `WIRE.md` by WP-PROTO).
    pub kind: u8,
    /// [`FLAG_MORE`] and [`FLAG_ZSTD`].
    pub flags: u8,
}

impl FrameHeader {
    /// Serialises the header.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; FRAME_HEADER_LEN] {
        let l = self.len.to_le_bytes();
        [
            l[0],
            l[1],
            l[2],
            l[3],
            self.lane as u8,
            self.kind,
            self.flags,
            0,
        ]
    }

    /// Parses a header; `None` for an unknown lane, an undefined flag bit
    /// or a non-zero reserved byte (each a protocol error).
    #[must_use]
    pub fn parse(b: &[u8; FRAME_HEADER_LEN]) -> Option<Self> {
        let lane = Lane::from_u8(b[4])?;
        let flags = b[6];
        if flags & !(FLAG_MORE | FLAG_ZSTD) != 0 || b[7] != 0 {
            return None;
        }
        Some(Self {
            len: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            lane,
            kind: b[5],
            flags,
        })
    }
}

/// Every error of this crate. Each one closes the connection unless the
/// caller's table in spec 6.13 says otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtoError {
    /// A frame header with an unknown lane, flag or reserved byte, a kind
    /// unknown on its lane, or a body that does not decode exactly.
    Malformed(&'static str),
    /// A frame, message, snapshot, page, blob or string over its cap.
    TooLarge {
        /// What was too large.
        what: &'static str,
        /// The cap.
        limit: u64,
    },
    /// A message whose feature was not negotiated.
    Feature(u64),
    /// zstd output over the kind's cap or a ratio over 1:256.
    Compression,
    /// A layout document that fails validation (spec 6.4).
    Layout(&'static str),
    /// A record stream error: unknown tag or bad length (spec 6.5).
    Record(&'static str),
    /// A snapshot section error (spec 6.5).
    Snapshot(&'static str),
    /// Not implemented by this build (the WP-0 skeleton's stubs).
    Unsupported(&'static str),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(w) => write!(f, "malformed {w}"),
            Self::TooLarge { what, limit } => write!(f, "{what} over its limit of {limit}"),
            Self::Feature(bit) => write!(f, "message of an unnegotiated feature ({bit:#x})"),
            Self::Compression => f.write_str("compressed body over its limit"),
            Self::Layout(w) => write!(f, "invalid layout document: {w}"),
            Self::Record(w) => write!(f, "invalid record stream: {w}"),
            Self::Snapshot(w) => write!(f, "invalid snapshot: {w}"),
            Self::Unsupported(w) => write!(f, "not implemented: {w}"),
        }
    }
}

impl std::error::Error for ProtoError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_header_round_trips_and_rejects_bad_bits() {
        let h = FrameHeader {
            len: 70_000,
            lane: Lane::Bulk,
            kind: 7,
            flags: FLAG_MORE | FLAG_ZSTD,
        };
        assert_eq!(FrameHeader::parse(&h.to_bytes()), Some(h));
        let mut b = h.to_bytes();
        b[4] = 5;
        assert_eq!(FrameHeader::parse(&b), None);
        let mut b = h.to_bytes();
        b[6] = 4;
        assert_eq!(FrameHeader::parse(&b), None);
        let mut b = h.to_bytes();
        b[7] = 1;
        assert_eq!(FrameHeader::parse(&b), None);
    }

    #[test]
    fn the_bridge_magic_is_never_a_valid_frame_length() {
        let m = crabitty_brand::BRIDGE_PREAMBLE_MAGIC;
        let len = u32::from_le_bytes([m[0], m[1], m[2], m[3]]);
        assert!(len > MAX_MAX_FRAME);
    }

    #[test]
    fn lanes_and_priorities() {
        for (i, l) in Lane::ALL.iter().enumerate() {
            assert_eq!(Lane::from_u8(i as u8), Some(*l));
        }
        assert_eq!(Lane::from_u8(5), None);
        let mut by_priority = Lane::ALL;
        by_priority.sort_by_key(|l| l.priority());
        assert_eq!(
            by_priority,
            [
                Lane::Control,
                Lane::Input,
                Lane::Stream,
                Lane::Plugin,
                Lane::Bulk
            ]
        );
        assert_eq!(Lane::Bulk.max_fragment(1 << 20), 16 << 10);
        assert_eq!(Lane::Stream.max_fragment(1 << 20), 64 << 10);
        assert_eq!(Lane::Control.max_fragment(MIN_MAX_FRAME), MIN_MAX_FRAME);
    }
}
