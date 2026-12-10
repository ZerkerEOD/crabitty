//! Kind numbers (normative in `WIRE.md`) and message bodies.
//!
//! A frame's `kind` names the message on its lane; the body is the
//! postcard encoding of the variant's fields in declaration order (exactly
//! what postcard writes after the variant index, so a body is
//! `postcard(msg)` without its leading varint). The variant order of the
//! lane enums in `msg.rs` is not a contract: kinds map to variants by
//! **name** here, and the variant index postcard uses internally is looked
//! up from serde's own variant list at run time. Field order within a
//! variant is frozen.
//!
//! The variant index never travels: the codec writes it in front of a
//! received body only to hand postcard a whole enum, and strips it from an
//! encoded one. Postcard writes it as a varint (one byte below 128, two from
//! 128 to 16 383), so the codec keeps the prefix's length beside the body and
//! a lane enum may have as many variants as its lane has kind numbers
//! (255; kind 0 is reserved).

use std::sync::OnceLock;

use serde::de::{self, Deserialize, Deserializer, Visitor};

use crate::Lane;
use crate::msg::{BulkMsg, ControlMsg, InputMsg, Message, PluginMsg, StreamMsg};

/// Which size cap of spec 6.13 a kind's reassembled body has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cap {
    /// `ClientHello` and `ServerHello`: `Limits::hello_bytes`.
    Hello,
    /// The 1 MiB control kinds.
    LargeControl,
    /// `HookCall` and `HookReply`: a payload of up to 1 MiB plus the other
    /// fields ([`crate::Limits::hook_message_bytes`]).
    Hook,
    /// `PanePaste`: a text of up to 1 MiB plus its other fields.
    Paste,
    /// Every other control kind (and `PaneGone`): 64 KiB.
    Control,
    /// `Input`.
    Input,
    /// `Snapshot`.
    Snapshot,
    /// `Output`.
    Output,
    /// `HistoryPage`.
    History,
    /// `BlobChunk`.
    Blob,
    /// Lane 4.
    Plugin,
}

/// Body bytes beyond a payload cap allowed for a message's other fields
/// (as `Message::size_cap`).
pub(crate) const OVERHEAD: usize = 64;

/// Largest `BlobChunk` payload (as `Message::size_cap`).
pub const BLOB_CHUNK_MAX: usize = 64 << 10;

impl Cap {
    /// The cap in bytes of a reassembled, decompressed body under `l`.
    pub(crate) fn bytes(self, l: &crate::Limits) -> usize {
        match self {
            Self::Hello => l.hello_bytes,
            Self::LargeControl => l.large_control_bytes,
            Self::Hook => l.hook_message_bytes(),
            Self::Paste => crate::automation::PASTE_BODY_MAX,
            Self::Control => l.control_bytes,
            Self::Input => l.input_bytes + OVERHEAD,
            Self::Snapshot => l.snapshot_bytes + OVERHEAD,
            Self::Output => l.output_bytes + OVERHEAD,
            Self::History => l.history_bytes + OVERHEAD,
            Self::Blob => BLOB_CHUNK_MAX + OVERHEAD,
            Self::Plugin => l.channel_message_bytes + 1024,
        }
    }

    /// Over this cap the message is refused but the connection survives
    /// (spec 6.13: refuse snapshot, refuse page); everything else closes.
    pub(crate) fn refusable(self) -> bool {
        matches!(self, Self::Snapshot | Self::History)
    }
}

/// `(kind, variant name, cap)` per lane. Kind 0 is never used. A kind is
/// never reused for another message (spec 26.2).
pub(crate) const CONTROL: &[(u8, &str, Cap)] = &[
    (0x01, "ClientHello", Cap::Hello),
    (0x02, "ServerHello", Cap::Hello),
    (0x03, "Refused", Cap::Control),
    (0x04, "Ping", Cap::Control),
    (0x05, "Pong", Cap::Control),
    (0x06, "Bye", Cap::Control),
    (0x07, "Error", Cap::Control),
    (0x08, "Done", Cap::Control),
    (0x10, "ListSessions", Cap::Control),
    (0x11, "SessionList", Cap::LargeControl),
    (0x12, "NewSession", Cap::Control),
    (0x13, "Created", Cap::Control),
    (0x14, "Attach", Cap::Control),
    (0x15, "Attached", Cap::LargeControl),
    (0x16, "Detach", Cap::Control),
    (0x17, "DetachClients", Cap::Control),
    (0x18, "KillSession", Cap::Control),
    (0x19, "RenameSession", Cap::Control),
    (0x1A, "KillServer", Cap::Control),
    (0x1B, "Resurrect", Cap::Control),
    (0x1C, "KillIdleSession", Cap::Control),
    // The overview (feature OVERVIEW): the tree of sessions.
    (0x1D, "TreeRequest", Cap::Control),
    (0x1E, "SessionTree", Cap::LargeControl),
    (0x20, "Intent", Cap::Control),
    (0x21, "IntentResult", Cap::Control),
    (0x22, "LayoutUpdate", Cap::LargeControl),
    (0x23, "SessionSize", Cap::Control),
    (0x24, "ClientArea", Cap::Control),
    (0x25, "Presence", Cap::Control),
    (0x26, "ViewMode", Cap::Control),
    (0x27, "IndependentFocus", Cap::Control),
    (0x30, "Subscribe", Cap::Control),
    (0x31, "Unsubscribe", Cap::Control),
    (0x32, "PaneMeta", Cap::Control),
    (0x33, "TrayPreview", Cap::Control),
    (0x34, "Ack", Cap::Control),
    (0x35, "HistoryRequest", Cap::Control),
    (0x36, "ResyncRequest", Cap::Control),
    (0x37, "BlobRequest", Cap::Control),
    // The overview (feature OVERVIEW): a peek at one pane.
    (0x38, "PanePeek", Cap::Control),
    (0x39, "PanePeeked", Cap::LargeControl),
    (0x40, "ClipboardWrite", Cap::LargeControl),
    (0x41, "ClipboardRead", Cap::Control),
    (0x42, "ClipboardAnswer", Cap::LargeControl),
    (0x43, "Notify", Cap::Control),
    (0x44, "ConfirmRequest", Cap::Control),
    (0x45, "ConfirmAnswer", Cap::Control),
    (0x46, "ListProfiles", Cap::Control),
    (0x47, "Profiles", Cap::Control),
    (0x48, "EventsSubscribe", Cap::Control),
    (0x49, "EventNotice", Cap::Control),
    (0x4A, "WatchRequest", Cap::Control),
    (0x4B, "WatchGranted", Cap::Control),
    (0x50, "HookCall", Cap::Hook),
    (0x51, "HookReply", Cap::Hook),
    (0x52, "IdentityRequest", Cap::Control),
    (0x53, "IdentityKey", Cap::Control),
    (0x54, "WatchInstall", Cap::Control),
    (0x55, "Unwatch", Cap::Control),
    (0x56, "UnwatchHost", Cap::Control),
    (0x57, "RelayEnroll", Cap::Control),
    (0x58, "RelayStatus", Cap::Control),
    (0x59, "RelayStatusReply", Cap::Control),
    (0x5A, "NotifyTest", Cap::Control),
    (0x5B, "SecretSet", Cap::Control),
    (0x5C, "SecretDelete", Cap::Control),
    (0x5D, "TmuxAdopt", Cap::Control),
    (0x5E, "VerifyLog", Cap::Control),
    (0x5F, "LogVerdict", Cap::Control),
    (0x60, "SetSizePolicy", Cap::Control),
    (0x61, "TmuxPane", Cap::Control),
    (0x62, "TmuxPaneIs", Cap::Control),
    // Programs that drive sessions (feature AUTOMATION).
    (0x63, "ManageLayout", Cap::Control),
    (0x64, "ManageDone", Cap::Control),
    (0x65, "TreeRequest2", Cap::Control),
    (0x66, "SessionTree2", Cap::LargeControl),
    (0x67, "PaneCapture2", Cap::Control),
    (0x68, "PaneCaptured2", Cap::LargeControl),
    (0x69, "NewSession2", Cap::Control),
    (0x6A, "Created2", Cap::Control),
    (0x6B, "ForgetDormant", Cap::Control),
    (0x6C, "ForgetDone", Cap::Control),
    (0x6D, "PaneInput", Cap::Control),
    (0x6E, "PaneInputDone", Cap::Control),
    // A window as a session (feature CLIENT_ENV): the window's whole
    // environment, up to 256 KiB, is over the 64 KiB control cap.
    (0x6F, "ClientEnv", Cap::LargeControl),
    // Phase 6 (supporter-services spec 6.4): feature DEVICES.
    (0x70, "PairRequest", Cap::Control),
    (0x71, "Paired", Cap::Control),
    (0x72, "InviteCreate", Cap::Control),
    (0x73, "Invitation", Cap::Control),
    (0x74, "InviteCancel", Cap::Control),
    (0x75, "DeviceAdd", Cap::Control),
    (0x76, "DeviceProof", Cap::Control),
    (0x77, "Proof", Cap::Control),
    (0x78, "DevicesList", Cap::Control),
    (0x79, "Devices", Cap::Control),
    (0x7A, "DeviceSet", Cap::Control),
    (0x7B, "DeviceRevoke", Cap::Control),
    (0x7C, "EnrollNonce", Cap::Control),
    (0x7D, "Nonce", Cap::Control),
    (0x7E, "EnrollOverSsh", Cap::Control),
    (0x7F, "RotateDeviceKey", Cap::Control),
    (0x80, "DaemonRotation", Cap::Control),
    (0x81, "RotationAck", Cap::Control),
    (0x82, "WatchPaired", Cap::Control),
    (0x83, "WatchPairedGranted", Cap::Control),
    (0x84, "PushTarget", Cap::Control),
    (0x85, "NotifyEpoch", Cap::Control),
    (0x86, "TicketRenew", Cap::Control),
    (0x87, "TicketIssued", Cap::Control),
    (0x88, "IdentityRequest2", Cap::Control),
    (0x89, "Dial", Cap::Control),
    (0x8A, "Dialed", Cap::Control),
    (0x8B, "DaemonInfo", Cap::Control),
    (0x8C, "DaemonInfoReply", Cap::Control),
    // J2 additions (feature DEVICES).
    (0x8D, "PairVia", Cap::Control),
    (0x8E, "PairedVia", Cap::Control),
    (0x8F, "PairViaCheck", Cap::Control),
    // Feature SERVICES.
    (0x90, "ServiceSet", Cap::Control),
    (0x91, "ServiceClear", Cap::Control),
    (0x92, "ServiceStatus", Cap::Control),
    (0x93, "ServiceStatusReply", Cap::Control),
    (0x94, "GrantDeposit", Cap::Control),
    (0x95, "GrantNeeds", Cap::Control),
    (0x96, "GrantNeedsReply", Cap::Control),
    // After Phase 6 (feature SERVICES).
    (0x97, "BrokerLinkStatus", Cap::Control),
    (0x98, "BrokerLinkStatusReply", Cap::Control),
    // The screen stream (feature AUTOMATION).
    (0x99, "ScreenWatch", Cap::Control),
    (0x9A, "ScreenAck", Cap::Control),
    (0x9B, "ScreenFrame", Cap::LargeControl),
    (0x9C, "ScreenGone", Cap::Control),
    (0x9D, "ScreenUnwatch", Cap::Control),
    // A window as a session (feature CLIENT_ENV): a session from a whole
    // layout document and its answer.
    (0x9E, "NewSessionLayout", Cap::LargeControl),
    (0x9F, "SessionBuilt", Cap::Control),
    // Feature SYNC.
    (0xA0, "JoinDeposit", Cap::Control),
    (0xA1, "SyncStatus", Cap::Control),
    (0xA2, "SyncStatusReply", Cap::Control),
    (0xA3, "JoinFetch", Cap::Control),
    (0xA4, "JoinWrap", Cap::Control),
    (0xA5, "ManagedApply", Cap::LargeControl),
    (0xA6, "ManagedApplied", Cap::Control),
    // J2 additions (feature SYNC).
    (0xA7, "SyncNow", Cap::Control),
    (0xA8, "SyncRotate", Cap::Control),
    (0xA9, "SyncRecovery", Cap::Control),
    (0xAA, "RecoveryCode", Cap::Control),
    // J3 additions (feature SYNC).
    (0xAB, "SyncInvite", Cap::Control),
    (0xAC, "SyncInviteUri", Cap::Control),
    (0xAD, "SyncJoin", Cap::Control),
    // After Phase 6 (feature SYNC).
    (0xAE, "JoinMint", Cap::Control),
    (0xAF, "JoinMinted", Cap::Control),
    // J2 additions (feature DEVICES).
    (0xB0, "RotateDaemonKey", Cap::Control),
    (0xB1, "DaemonKeyRotation", Cap::Control),
    // J3 addition (feature DEVICES).
    (0xB2, "RotateRoute", Cap::Control),
    // After Phase 6 (feature DEVICES).
    (0xB3, "KnownDaemons", Cap::Control),
    (0xB4, "KnownDaemonsReply", Cap::LargeControl),
    // Phase 7 (mobile spec 18.2; feature DEVICES).
    (0xB5, "DeviceLeave", Cap::Control),
    // Phase 7 (feature DEVICES; sent only when `EPOCH_ACK` was granted).
    (0xB6, "NotifyEpochAck", Cap::Control),
    // A window as a session (feature CLIENT_ENV): a tab leaves its session.
    (0xB7, "BreakTab", Cap::Control),
    // One large paste (feature PASTE).
    (0xB8, "PanePaste", Cap::Paste),
    // A restored window as a session with its panes' first lines (feature
    // PRELUDE).
    (0xB9, "NewSessionLayout2", Cap::LargeControl),
    // Bring here (feature MOVE_IN): a session, a tab or a pane joins
    // another session; a pane leaves as a session of its own. 0xBE and
    // 0xBF stay free.
    (0xBA, "MoveIn", Cap::Control),
    (0xBB, "MovedIn", Cap::Control),
    (0xBC, "SessionMerged", Cap::Control),
    (0xBD, "BreakPane", Cap::Control),
    // After Phase 6 (feature DEVICES; `devices rotate-key`).
    (0xC0, "RotateOwnKey", Cap::Control),
    (0xC1, "OwnKeyRotation", Cap::Control),
    // Who shows a session (feature SHOWN).
    (0xC2, "ClientPlace", Cap::Control),
    (0xC3, "SessionShown", Cap::Control),
    (0xC4, "RaiseView", Cap::Control),
    (0xC5, "RaiseDone", Cap::Control),
    (0xC6, "RaiseAsked", Cap::Control),
    // Figures of the session's machine (feature HOST_STATS).
    (0xC7, "StatsSubscribe", Cap::Control),
    (0xC8, "StatsUnsubscribe", Cap::Control),
    (0xC9, "HostStats", Cap::Control),
    // Whether the daemon could read its config file (feature
    // CONFIG_STATE).
    (0xCA, "ConfigWatch", Cap::Control),
    (0xCB, "ConfigState", Cap::Control),
    // Panes connected with ssh (feature REMOTE_MARKS). 0xCE and 0xCF stay
    // free.
    (0xCC, "IntentSsh", Cap::Control),
    (0xCD, "LayoutRemotes", Cap::LargeControl),
    // Window hand-over (feature PROMOTE): which pane the asker runs in.
    (0xD0, "WhereAmI", Cap::Control),
    (0xD1, "Here", Cap::Control),
    (0xD2, "Nowhere", Cap::Control),
    // Who is attached to a session (feature ROSTER).
    (0xD3, "Roster", Cap::Control),
    // Sharing with other accounts (feature SHARING; 0xD6 also needs
    // ACCOUNT_IDS, 0xD7 ACCOUNT_IDS and SHARE_APPLIED). 0xD8 to 0xDF stay
    // free for sharing.
    (0xD4, "SharingStatusRequest", Cap::Control),
    (0xD5, "SharingStatus", Cap::Control),
    (0xD6, "SharingStatus2", Cap::Control),
    (0xD7, "SharingStatus3", Cap::Control),
    // Command records (feature COMMANDS) and the cancel of a call (feature
    // CONTROL).
    (0xE0, "CommandsRequest", Cap::Control),
    (0xE1, "CommandsReply", Cap::LargeControl),
    (0xE2, "CallError", Cap::Control),
    (0xE3, "CallCancel", Cap::Control),
    // The control calls (feature CONTROL) and the tokens. 0xF0 to 0xF2
    // are not used; 0xFA to 0xFF stay free for the control calls.
    (0xE4, "ControlOpen", Cap::Control),
    (0xE5, "ControlOpened", Cap::LargeControl),
    (0xE6, "PaneSend", Cap::Control),
    (0xE7, "PaneSent", Cap::Control),
    (0xE8, "PaneCapture", Cap::Control),
    (0xE9, "PaneCaptured", Cap::LargeControl),
    (0xEA, "PaneRead", Cap::Control),
    (0xEB, "PaneRows", Cap::LargeControl),
    (0xEC, "PaneWait", Cap::Control),
    (0xED, "PaneWaited", Cap::Control),
    (0xEE, "PaneRun", Cap::Control),
    (0xEF, "PaneRan", Cap::LargeControl),
    (0xF3, "ControlNotice", Cap::Control),
    (0xF4, "ControlKick", Cap::Control),
    (0xF5, "TokenMint", Cap::Control),
    (0xF6, "TokenMinted", Cap::Control),
    (0xF7, "TokenList", Cap::Control),
    (0xF8, "TokenListed", Cap::LargeControl),
    (0xF9, "TokenRevoke", Cap::Control),
];

/// Lane 1.
pub(crate) const INPUT: &[(u8, &str, Cap)] = &[(0x01, "Input", Cap::Input)];

/// Lane 2.
pub(crate) const STREAM: &[(u8, &str, Cap)] = &[
    (0x01, "Snapshot", Cap::Snapshot),
    (0x02, "Output", Cap::Output),
    (0x03, "PaneGone", Cap::Control),
];

/// Lane 3.
pub(crate) const BULK: &[(u8, &str, Cap)] = &[
    (0x01, "HistoryPage", Cap::History),
    (0x02, "BlobChunk", Cap::Blob),
];

/// Lane 4.
pub(crate) const PLUGIN: &[(u8, &str, Cap)] = &[
    (0x01, "ChannelOpen", Cap::Plugin),
    (0x02, "ChannelOpened", Cap::Plugin),
    (0x03, "ChannelRefused", Cap::Plugin),
    (0x04, "ChannelData", Cap::Plugin),
    (0x05, "ChannelClose", Cap::Plugin),
];

/// The kind table of a lane.
pub(crate) fn table(lane: Lane) -> &'static [(u8, &'static str, Cap)] {
    match lane {
        Lane::Control => CONTROL,
        Lane::Input => INPUT,
        Lane::Stream => STREAM,
        Lane::Bulk => BULK,
        Lane::Plugin => PLUGIN,
    }
}

/// Every `(lane, kind, variant name)` of protocol version 1 (`WIRE.md`).
pub fn kind_table() -> impl Iterator<Item = (Lane, u8, &'static str)> {
    Lane::ALL
        .into_iter()
        .flat_map(|lane| table(lane).iter().map(move |(k, n, _)| (lane, *k, *n)))
}

// ------------------------------------------------------------------ variant names

/// A deserializer that only answers `deserialize_enum`, to read the
/// variant list serde's derive passes there.
struct VariantNames;

#[derive(Debug)]
struct Captured(&'static [&'static str]);

impl std::fmt::Display for Captured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("variant names")
    }
}

impl std::error::Error for Captured {}

impl de::Error for Captured {
    fn custom<T: std::fmt::Display>(_: T) -> Self {
        Self(&[])
    }
}

impl<'de> Deserializer<'de> for VariantNames {
    type Error = Captured;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Captured> {
        Err(Captured(&[]))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Captured> {
        Err(Captured(variants))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
        byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map
        struct identifier ignored_any
    }
}

/// The variant names of a serde-derived enum, in declaration order.
fn variants<T: for<'de> Deserialize<'de>>() -> &'static [&'static str] {
    match T::deserialize(VariantNames) {
        Err(Captured(v)) => v,
        Ok(_) => &[],
    }
}

/// Per lane: kind → postcard variant index, and variant index → table
/// entry.
struct LaneMap {
    by_kind: [Option<u32>; 256],
    by_index: Vec<Option<usize>>,
}

fn build(names: &[&str], t: &[(u8, &str, Cap)]) -> LaneMap {
    let mut m = LaneMap {
        by_kind: [None; 256],
        by_index: vec![None; names.len()],
    };
    for (i, (kind, name, _)) in t.iter().enumerate() {
        if let Some(idx) = names.iter().position(|n| n == name)
            && let Ok(idx32) = u32::try_from(idx)
        {
            m.by_kind[usize::from(*kind)] = Some(idx32);
            m.by_index[idx] = Some(i);
        }
    }
    m
}

/// Appends postcard's encoding of variant index `idx` (an unsigned LEB128
/// varint) to `out` and returns its length.
pub(crate) fn push_index(idx: u32, out: &mut Vec<u8>) -> usize {
    let start = out.len();
    let mut v = idx;
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return out.len() - start;
        }
        out.push(b | 0x80);
    }
}

/// The variant index at the start of an encoded enum and its length in
/// bytes (as postcard wrote it: at most 5 bytes for a `u32`).
pub(crate) fn split_index(b: &[u8]) -> Option<(u32, usize)> {
    let mut v: u64 = 0;
    for (i, byte) in b.iter().take(5).enumerate() {
        v |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((u32::try_from(v).ok()?, i + 1));
        }
    }
    None
}

fn maps() -> &'static [LaneMap; 5] {
    static MAPS: OnceLock<[LaneMap; 5]> = OnceLock::new();
    MAPS.get_or_init(|| {
        [
            build(variants::<ControlMsg>(), CONTROL),
            build(variants::<InputMsg>(), INPUT),
            build(variants::<StreamMsg>(), STREAM),
            build(variants::<BulkMsg>(), BULK),
            build(variants::<PluginMsg>(), PLUGIN),
        ]
    })
}

/// The postcard variant index of `kind` on `lane`, and its cap; `None`
/// for a kind unknown on that lane.
pub(crate) fn lookup(lane: Lane, kind: u8) -> Option<(u32, Cap)> {
    let idx = maps()[lane as usize].by_kind[usize::from(kind)]?;
    let entry = *maps()[lane as usize].by_index.get(idx as usize)?;
    Some((idx, table(lane)[entry?].2))
}

/// The table entry of postcard variant index `idx` on `lane`.
fn entry_of(lane: Lane, idx: u32) -> Option<(u8, &'static str, Cap)> {
    let e = (*maps()[lane as usize].by_index.get(idx as usize)?)?;
    Some(table(lane)[e])
}

/// A message's kind number and variant name (`WIRE.md`).
///
/// Serialises the message to find its variant, so it is meant for tests
/// and diagnostics, not the hot path.
#[must_use]
pub fn kind_of(m: &Message) -> (Lane, u8, &'static str) {
    let mut v = Vec::new();
    let lane = m.lane();
    match encode_body(m, &mut v) {
        Ok(_) => split_index(&v)
            .and_then(|(idx, _)| entry_of(lane, idx))
            .map_or((lane, 0, "?"), |(k, n, _)| (lane, k, n)),
        Err(_) => (lane, 0, "?"),
    }
}

/// What [`encode_body`] found: the lane, kind and cap of the message and
/// the length of the variant index in front of the body.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Encoded {
    pub(crate) lane: Lane,
    pub(crate) kind: u8,
    pub(crate) cap: Cap,
    pub(crate) prefix: usize,
}

/// Serialises `m` as `variant index (varint) ‖ body` into `out` (cleared
/// first). `out[prefix..]` is the frame body.
pub(crate) fn encode_body(m: &Message, out: &mut Vec<u8>) -> Result<Encoded, crate::ProtoError> {
    out.clear();
    let lane = m.lane();
    let taken = std::mem::take(out);
    let r = match m {
        Message::Control(c) => postcard::to_extend(c, taken),
        Message::Input(c) => postcard::to_extend(c, taken),
        Message::Stream(c) => postcard::to_extend(c, taken),
        Message::Bulk(c) => postcard::to_extend(c, taken),
        Message::Plugin(c) => postcard::to_extend(c, taken),
    };
    *out = r.map_err(|_| crate::ProtoError::Malformed("message does not serialise"))?;
    let (idx, prefix) = split_index(out).ok_or(crate::ProtoError::Malformed("no variant index"))?;
    let (kind, _, cap) =
        entry_of(lane, idx).ok_or(crate::ProtoError::Malformed("message without a kind"))?;
    Ok(Encoded {
        lane,
        kind,
        cap,
        prefix,
    })
}

/// Decodes `buf` = `variant index (varint) ‖ body` of `lane` exactly (no
/// trailing bytes, spec 6.13).
pub(crate) fn decode_body(lane: Lane, buf: &[u8]) -> Result<Message, crate::ProtoError> {
    fn exact<'a, T: Deserialize<'a>>(b: &'a [u8]) -> Result<T, crate::ProtoError> {
        match postcard::take_from_bytes::<T>(b) {
            Ok((v, [])) => Ok(v),
            Ok(_) => Err(crate::ProtoError::Malformed("trailing bytes in body")),
            Err(_) => Err(crate::ProtoError::Malformed("body")),
        }
    }
    Ok(match lane {
        Lane::Control => Message::Control(exact(buf)?),
        Lane::Input => Message::Input(exact(buf)?),
        Lane::Stream => Message::Stream(exact(buf)?),
        Lane::Bulk => Message::Bulk(exact(buf)?),
        Lane::Plugin => Message::Plugin(exact(buf)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_has_exactly_one_kind_and_every_kind_a_variant() {
        let lanes: [(Lane, &[&str]); 5] = [
            (Lane::Control, variants::<ControlMsg>()),
            (Lane::Input, variants::<InputMsg>()),
            (Lane::Stream, variants::<StreamMsg>()),
            (Lane::Bulk, variants::<BulkMsg>()),
            (Lane::Plugin, variants::<PluginMsg>()),
        ];
        for (lane, names) in lanes {
            assert!(!names.is_empty() && names.len() < 0x100, "{lane:?}");
            let t = table(lane);
            assert_eq!(t.len(), names.len(), "{lane:?}: kinds vs variants");
            for n in names {
                assert_eq!(
                    t.iter().filter(|(_, name, _)| name == n).count(),
                    1,
                    "{lane:?} {n}"
                );
            }
            let mut kinds: Vec<u8> = t.iter().map(|e| e.0).collect();
            kinds.sort_unstable();
            kinds.dedup();
            assert_eq!(kinds.len(), t.len(), "{lane:?}: a kind used twice");
            assert!(!kinds.contains(&0), "{lane:?}: kind 0 is reserved");
            for (kind, _, cap) in t {
                assert_eq!(lookup(lane, *kind).map(|x| x.1), Some(*cap));
            }
        }
    }

    /// A lane enum may grow past 128 variants: postcard then writes a
    /// two-byte variant index, which the codec keeps beside the body and
    /// never sends (the one-byte index of the first codec allowed only 128
    /// variants per lane).
    #[test]
    fn variant_indices_from_128_up_map_and_frame() {
        use serde::Serialize;

        // Postcard's variant index is exactly our varint.
        struct Variant(u32);
        impl Serialize for Variant {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_newtype_variant("Big", self.0, "v", &0xABu8)
            }
        }
        for idx in [0u32, 1, 127, 128, 129, 254, 255, 16_383, 16_384, u32::MAX] {
            let mut want = Vec::new();
            let n = push_index(idx, &mut want);
            assert_eq!(n, want.len());
            want.push(0xAB);
            assert_eq!(postcard::to_stdvec(&Variant(idx)).unwrap(), want, "{idx}");
            assert_eq!(split_index(&want), Some((idx, n)));
            assert_eq!(postcard::from_bytes::<u32>(&want[..n]).unwrap(), idx);
        }
        assert_eq!(split_index(&[]), None);
        assert_eq!(split_index(&[0x80]), None);
        assert_eq!(split_index(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F]), None);

        // A lane of 255 kinds over 300 variants (some without a kind).
        let names: Vec<String> = (0..300).map(|i| format!("V{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let table: Vec<(u8, &str, Cap)> = (1..=255u8)
            .map(|k| (k, names[usize::from(k) + 40], Cap::Control))
            .collect();
        let m = build(&names, &table);
        for (k, name, _) in &table {
            let idx = m.by_kind[usize::from(*k)].unwrap();
            assert_eq!(names[idx as usize], *name);
            assert_eq!(table[m.by_index[idx as usize].unwrap()].0, *k);
        }
        assert!(m.by_kind[0].is_none());
        assert!(m.by_index[..41].iter().all(Option::is_none));
    }

    #[test]
    fn large_control_caps_match_is_large() {
        for (_, name, cap) in CONTROL {
            let large = [
                "LayoutUpdate",
                "Attached",
                "SessionList",
                "ClipboardWrite",
                "ClipboardAnswer",
                "ManagedApply",
                "KnownDaemonsReply",
                "CommandsReply",
                "ControlOpened",
                "PaneCaptured",
                "PaneRows",
                "PaneRan",
                "TokenListed",
                "SessionTree",
                "PanePeeked",
                "SessionTree2",
                "PaneCaptured2",
                "ScreenFrame",
                "ClientEnv",
                "NewSessionLayout",
                "NewSessionLayout2",
                "LayoutRemotes",
            ]
            .contains(name);
            assert_eq!(*cap == Cap::LargeControl, large, "{name}");
            let hook = ["HookCall", "HookReply"].contains(name);
            assert_eq!(*cap == Cap::Hook, hook, "{name}");
            assert_eq!(*cap == Cap::Paste, *name == "PanePaste", "{name}");
        }
    }
}
