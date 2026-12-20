//! What a peer from another account may send and is sent, decided kind
//! by kind. Each message kind of the protocol stands in exactly one of the
//! two lists of its direction; a new kind is in neither, and the test
//! fails until somebody decides it. The lists are checked against the
//! daemon's own (`conn::guest_may_send`, `conn::guest_may_receive`,
//! `intents::guest_intent_allowed`) with one sample of every kind: the
//! samples of the wire fixtures.

use std::collections::BTreeSet;

use crabitty_session_proto::{Message, kind_of, kind_table};
use crabitty_sessiond::conn::{control_may_send, guest_may_receive, guest_may_send};
use crabitty_sessiond::intents::guest_intent_allowed;

#[path = "../../session-proto/tests/support/samples.rs"]
#[allow(dead_code)]
mod samples;

/// What a guest may send: the requests of a client that watches and types
/// in the session it was given, the control calls on that session (with
/// its entry's role as their ceiling), and nothing that manages the daemon.
const MAY_SEND: &[&str] = &[
    "Ping",
    "Pong",
    "Bye",
    "Error",
    "ListSessions",
    "Attach",
    "Detach",
    "Intent",
    "ClientArea",
    "Presence",
    "ViewMode",
    "IndependentFocus",
    "Subscribe",
    "Unsubscribe",
    "Ack",
    "HistoryRequest",
    "ResyncRequest",
    "BlobRequest",
    "CommandsRequest",
    "Input",
    // Moved here on 2026-11-27: a program of a listed account reads and
    // (read-write) types through the control calls, as its client could.
    "ControlOpen",
    "PaneSend",
    "PaneCapture",
    "PaneRead",
    "PaneWait",
    "PaneRun",
    "CallCancel",
    // Added on 2026-11-28: the overview of the sessions of its scope and
    // a peek at one of their panes.
    "TreeRequest",
    "PanePeek",
    // Added on 2026-12-03: what programs that drive sessions read and
    // type, as the requests above (the tree with process facts, a capture
    // with colours, keys, the screen stream).
    "TreeRequest2",
    "PaneCapture2",
    "PaneInput",
    "ScreenWatch",
    "ScreenAck",
    "ScreenUnwatch",
    // Added on 2026-12-03: one large paste, as `PaneInput`.
    "PanePaste",
    // Added on 2026-12-05: which window shows its attachment (taken and
    // never passed on), and the figures of the machine (sent without disks
    // and commands).
    "ClientPlace",
    "StatsSubscribe",
    "StatsUnsubscribe",
];

/// What a guest may not send.
const MAY_NOT_SEND: &[&str] = &[
    // Added on 2026-12-10: a pane the owner's daemon connects with ssh,
    // and the connections of a session layout's panes (a guest is never
    // offered the bit).
    "IntentSsh",
    "LayoutRemotes",
    // Added on 2026-12-06: whether the owner's config file could be read
    // (a guest is never offered the bit), and its answer.
    "ConfigWatch",
    "ConfigState",
    // Added on 2026-12-05: bring here (a guest is never offered the bit),
    // raising another client's window, and the answers and pushes a daemon
    // sends.
    "MoveIn",
    "BreakPane",
    "RaiseView",
    "MovedIn",
    "SessionMerged",
    "SessionShown",
    "RaiseDone",
    "RaiseAsked",
    "HostStats",
    // Added on 2026-12-03: a window's environment, a session from a
    // layout, a tab that leaves its session (a guest cannot create a
    // session), and their answer.
    "ClientEnv",
    "NewSessionLayout",
    "BreakTab",
    "SessionBuilt",
    // Added on 2026-12-04: a restored window's session with its panes'
    // first lines.
    "NewSessionLayout2",
    // Added on 2026-12-03: managing from programs that drive sessions, and
    // the answers of programs' requests (a daemon sends those).
    "ManageLayout",
    "NewSession2",
    "ForgetDormant",
    "ManageDone",
    "SessionTree2",
    "PaneCaptured2",
    "Created2",
    "ForgetDone",
    "PaneInputDone",
    "ScreenFrame",
    "ScreenGone",
    "ClientHello",
    "ServerHello",
    "Refused",
    "Done",
    "SessionList",
    "NewSession",
    "Created",
    "Attached",
    "DetachClients",
    "KillSession",
    "KillIdleSession",
    "RenameSession",
    "KillServer",
    "Resurrect",
    "IntentResult",
    "LayoutUpdate",
    "SessionSize",
    "PaneMeta",
    "TrayPreview",
    "ClipboardWrite",
    "ClipboardRead",
    "ClipboardAnswer",
    "Notify",
    "ConfirmRequest",
    "ConfirmAnswer",
    "ListProfiles",
    "Profiles",
    "EventsSubscribe",
    "EventNotice",
    "WatchRequest",
    "WatchGranted",
    "HookCall",
    "HookReply",
    "IdentityRequest",
    "IdentityKey",
    "WatchInstall",
    "Unwatch",
    "UnwatchHost",
    "RelayEnroll",
    "RelayStatus",
    "RelayStatusReply",
    "NotifyTest",
    "SecretSet",
    "SecretDelete",
    "TmuxAdopt",
    "VerifyLog",
    "LogVerdict",
    "SetSizePolicy",
    "TmuxPane",
    "TmuxPaneIs",
    "PairRequest",
    "Paired",
    "InviteCreate",
    "Invitation",
    "InviteCancel",
    "DeviceAdd",
    "DeviceProof",
    "Proof",
    "DevicesList",
    "Devices",
    "DeviceSet",
    "DeviceRevoke",
    "EnrollNonce",
    "Nonce",
    "EnrollOverSsh",
    "RotateDeviceKey",
    "DaemonRotation",
    "RotationAck",
    "WatchPaired",
    "WatchPairedGranted",
    "PushTarget",
    "NotifyEpoch",
    "TicketRenew",
    "TicketIssued",
    "IdentityRequest2",
    "Dial",
    "Dialed",
    "DaemonInfo",
    "DaemonInfoReply",
    "PairVia",
    "PairedVia",
    "PairViaCheck",
    "ServiceSet",
    "ServiceClear",
    "ServiceStatus",
    "ServiceStatusReply",
    "GrantDeposit",
    "GrantNeeds",
    "GrantNeedsReply",
    "BrokerLinkStatus",
    "BrokerLinkStatusReply",
    "JoinDeposit",
    "SyncStatus",
    "SyncStatusReply",
    "JoinFetch",
    "JoinWrap",
    "ManagedApply",
    "ManagedApplied",
    "SyncNow",
    "SyncRotate",
    "SyncRecovery",
    "RecoveryCode",
    "SyncInvite",
    "SyncInviteUri",
    "SyncJoin",
    "JoinMint",
    "JoinMinted",
    "RotateDaemonKey",
    "DaemonKeyRotation",
    "RotateRoute",
    "KnownDaemons",
    "KnownDaemonsReply",
    "DeviceLeave",
    "NotifyEpochAck",
    "RotateOwnKey",
    "OwnKeyRotation",
    "WhereAmI",
    "Here",
    "Nowhere",
    "CommandsReply",
    "CallError",
    "ControlOpened",
    "PaneSent",
    "PaneCaptured",
    "PaneRows",
    "PaneWaited",
    "PaneRan",
    "ControlNotice",
    "ControlKick",
    "TokenMint",
    "TokenMinted",
    "TokenList",
    "TokenListed",
    "TokenRevoke",
    "SharingStatusRequest",
    "SharingStatus",
    "SharingStatus2",
    "SharingStatus3",
    "Roster",
    "SessionTree",
    "PanePeeked",
    "Snapshot",
    "Output",
    "PaneGone",
    "HistoryPage",
    "BlobChunk",
    "ChannelOpen",
    "ChannelOpened",
    "ChannelRefused",
    "ChannelData",
    "ChannelClose",
];

/// What a guest is sent: the hello's answer, its own session's layout,
/// screens and history, and the answers to what it may ask.
const IS_SENT: &[&str] = &[
    // Added on 2026-12-03: the answers to what it may ask of programs that
    // drive sessions, and the screens it watches.
    "SessionTree2",
    "PaneCaptured2",
    "PaneInputDone",
    "ScreenFrame",
    "ScreenGone",
    "ServerHello",
    "Refused",
    "Ping",
    "Pong",
    "Bye",
    "Error",
    "SessionList",
    "Attached",
    "LayoutUpdate",
    "SessionSize",
    "PaneMeta",
    "TrayPreview",
    "IntentResult",
    "CommandsReply",
    "CallError",
    // Who is attached to its session, the owner's devices under the
    // owner's name.
    "Roster",
    // Moved here on 2026-11-27: the answers to its own control open and
    // calls.
    "ControlOpened",
    "PaneSent",
    "PaneCaptured",
    "PaneRows",
    "PaneWaited",
    "PaneRan",
    // Added on 2026-11-28: the answers to its overview requests.
    "SessionTree",
    "PanePeeked",
    // Added on 2026-12-05: who shows the sessions of its scope (every view
    // without its process, window or raise) and the machine's figures
    // (without disks and commands).
    "SessionShown",
    "HostStats",
    "Snapshot",
    "Output",
    "PaneGone",
    "HistoryPage",
    "BlobChunk",
];

/// What a guest is never sent: the owner's clipboard, notifications,
/// prompts and events, and every answer to a request it may not make.
const IS_NEVER_SENT: &[&str] = &[
    // Added on 2026-12-10: only a client sends them.
    "IntentSsh",
    "LayoutRemotes",
    // Added on 2026-12-06: whether the owner's config file could be read.
    "ConfigWatch",
    "ConfigState",
    // Added on 2026-12-05: bring here and a raise, which a guest neither
    // asks for nor is asked, and the requests of a client.
    "MovedIn",
    "SessionMerged",
    "RaiseDone",
    "RaiseAsked",
    "MoveIn",
    "BreakPane",
    "ClientPlace",
    "RaiseView",
    "StatsSubscribe",
    "StatsUnsubscribe",
    // Added on 2026-12-03: a window's session requests and their answer.
    "SessionBuilt",
    "ClientEnv",
    "NewSessionLayout",
    "BreakTab",
    // Added on 2026-12-04: a restored window's session request.
    "NewSessionLayout2",
    // Added on 2026-12-03: the answers to managing requests it may not
    // make, and the requests of programs that drive sessions.
    "ManageDone",
    "Created2",
    "ForgetDone",
    "ManageLayout",
    "TreeRequest2",
    "PaneCapture2",
    "NewSession2",
    "ForgetDormant",
    "PaneInput",
    "PanePaste",
    "ScreenWatch",
    "ScreenAck",
    "ScreenUnwatch",
    "ClientHello",
    "Done",
    "ListSessions",
    "NewSession",
    "Created",
    "Attach",
    "Detach",
    "DetachClients",
    "KillSession",
    "KillIdleSession",
    "RenameSession",
    "KillServer",
    "Resurrect",
    "Intent",
    "ClientArea",
    "Presence",
    "ViewMode",
    "IndependentFocus",
    "Subscribe",
    "Unsubscribe",
    "Ack",
    "HistoryRequest",
    "ResyncRequest",
    "BlobRequest",
    "ClipboardWrite",
    "ClipboardRead",
    "ClipboardAnswer",
    "Notify",
    "ConfirmRequest",
    "ConfirmAnswer",
    "ListProfiles",
    "Profiles",
    "EventsSubscribe",
    "EventNotice",
    "WatchRequest",
    "WatchGranted",
    "HookCall",
    "HookReply",
    "IdentityRequest",
    "IdentityKey",
    "WatchInstall",
    "Unwatch",
    "UnwatchHost",
    "RelayEnroll",
    "RelayStatus",
    "RelayStatusReply",
    "NotifyTest",
    "SecretSet",
    "SecretDelete",
    "TmuxAdopt",
    "VerifyLog",
    "LogVerdict",
    "SetSizePolicy",
    "TmuxPane",
    "TmuxPaneIs",
    "PairRequest",
    "Paired",
    "InviteCreate",
    "Invitation",
    "InviteCancel",
    "DeviceAdd",
    "DeviceProof",
    "Proof",
    "DevicesList",
    "Devices",
    "DeviceSet",
    "DeviceRevoke",
    "EnrollNonce",
    "Nonce",
    "EnrollOverSsh",
    "RotateDeviceKey",
    "DaemonRotation",
    "RotationAck",
    "WatchPaired",
    "WatchPairedGranted",
    "PushTarget",
    "NotifyEpoch",
    "TicketRenew",
    "TicketIssued",
    "IdentityRequest2",
    "Dial",
    "Dialed",
    "DaemonInfo",
    "DaemonInfoReply",
    "PairVia",
    "PairedVia",
    "PairViaCheck",
    "ServiceSet",
    "ServiceClear",
    "ServiceStatus",
    "ServiceStatusReply",
    "GrantDeposit",
    "GrantNeeds",
    "GrantNeedsReply",
    "BrokerLinkStatus",
    "BrokerLinkStatusReply",
    "JoinDeposit",
    "SyncStatus",
    "SyncStatusReply",
    "JoinFetch",
    "JoinWrap",
    "ManagedApply",
    "ManagedApplied",
    "SyncNow",
    "SyncRotate",
    "SyncRecovery",
    "RecoveryCode",
    "SyncInvite",
    "SyncInviteUri",
    "SyncJoin",
    "JoinMint",
    "JoinMinted",
    "RotateDaemonKey",
    "DaemonKeyRotation",
    "RotateRoute",
    "KnownDaemons",
    "KnownDaemonsReply",
    "DeviceLeave",
    "NotifyEpochAck",
    "RotateOwnKey",
    "OwnKeyRotation",
    "WhereAmI",
    "Here",
    "Nowhere",
    "CommandsRequest",
    "CallCancel",
    "ControlOpen",
    "PaneSend",
    "PaneCapture",
    "PaneRead",
    "PaneWait",
    "PaneRun",
    "ControlNotice",
    "ControlKick",
    "TokenMint",
    "TokenMinted",
    "TokenList",
    "TokenListed",
    "TokenRevoke",
    "SharingStatusRequest",
    "SharingStatus",
    "SharingStatus2",
    "SharingStatus3",
    "TreeRequest",
    "PanePeek",
    "Input",
    "ChannelOpen",
    "ChannelOpened",
    "ChannelRefused",
    "ChannelData",
    "ChannelClose",
];

/// What a connection may send once it has sent `ControlOpen`: liveness,
/// leaving, the open itself, the calls on panes, cancelling one, command
/// records and events. Every other kind is refused, so a control
/// connection is never also a client.
const CONTROL_MAY_SEND: &[&str] = &[
    // Added on 2026-12-03: the same calls with colours, modes and keys.
    "PaneCapture2",
    "PaneInput",
    // Added on 2026-12-03: one large paste.
    "PanePaste",
    "Ping",
    "Pong",
    "Bye",
    "Error",
    "ControlOpen",
    "PaneSend",
    "PaneCapture",
    "PaneRead",
    "PaneWait",
    "PaneRun",
    "CallCancel",
    "CommandsRequest",
    "EventsSubscribe",
];

/// The intents a guest that may write may send: the layout of the session
/// it shares.
const INTENTS: &[&str] = &[
    "NewTab",
    "CloseTab",
    "GotoTab",
    "MoveTab",
    "RenameTab",
    "DuplicateTab",
    "Split",
    "ClosePane",
    "FocusPane",
    "FocusDirection",
    "CyclePane",
    "ResizePane",
    "DragDivider",
    "Equalize",
    "ToggleZoom",
    "Park",
    "RestoreParked",
    "DismissParked",
    "UndoPark",
    "ToggleTraySeen",
    "Job",
    "RespawnPane",
    "SetMonitor",
    // Added on 2026-12-20: moving a pane inside the shared session (to a
    // tab of its own, into another tab, swapped with a neighbour), as
    // moving a tab and parking a pane are. Bringing a pane in from another
    // session stays refused (`MoveIn` is on the other list).
    "PaneToTab",
    "JoinPane",
    "SwapPane",
];

/// The intents that manage the session itself: never from a guest.
const INTENTS_REFUSED: &[&str] = &["RenameSession", "SetSizePolicy"];

fn check(direction: &str, yes: &[&str], no: &[&str], decided: fn(&Message) -> bool) {
    let mut seen = BTreeSet::new();
    for m in samples::all() {
        let (_, _, name) = kind_of(&m);
        assert!(seen.insert(name), "{name}: two kinds share the name");
        assert!(
            yes.contains(&name) != no.contains(&name),
            "{name} ({direction}): name it in exactly one of the two lists, \
             after deciding whether a peer from another account may have it"
        );
        assert_eq!(decided(&m), yes.contains(&name), "{name} ({direction})");
    }
    // Every kind of the protocol was looked at, and no name is left over
    // from a kind that is gone.
    for (_, _, name) in kind_table() {
        assert!(seen.contains(name), "{name} has no sample");
    }
    for name in yes.iter().chain(no) {
        assert!(seen.contains(name), "{name} is not a message kind");
    }
    assert_eq!(yes.len() + no.len(), seen.len(), "a name is listed twice");
}

#[test]
fn every_kind_is_decided_for_what_a_guest_may_send() {
    check("to the daemon", MAY_SEND, MAY_NOT_SEND, guest_may_send);
}

#[test]
fn every_kind_is_decided_for_what_a_guest_is_sent() {
    check("to the guest", IS_SENT, IS_NEVER_SENT, guest_may_receive);
}

/// The short list of a control connection holds exactly the names above;
/// a new kind is refused until it is added here and in the daemon's list.
#[test]
fn a_control_connection_may_send_the_short_list_and_nothing_else() {
    let mut allowed = 0;
    for m in samples::all() {
        let (_, _, name) = kind_of(&m);
        let listed = CONTROL_MAY_SEND.contains(&name);
        assert_eq!(control_may_send(&m), listed, "{name}");
        allowed += usize::from(listed);
    }
    assert_eq!(allowed, CONTROL_MAY_SEND.len(), "a listed name has no kind");
    // A guest's control connection may send what is on both lists. Of the
    // control connection's list, a guest may not subscribe to events (it is
    // sent none); everything else of it is on the guest's list.
    for name in CONTROL_MAY_SEND {
        assert_eq!(
            MAY_SEND.contains(name),
            *name != "EventsSubscribe",
            "{name}"
        );
    }
    // What a guest may never do through the calls: disconnect a program,
    // see the programs, use a token.
    for name in ["ControlKick", "TokenMint", "TokenList", "TokenRevoke"] {
        assert!(MAY_NOT_SEND.contains(&name), "{name}");
    }
    for name in ["ControlNotice", "TokenMinted", "TokenListed", "EventNotice"] {
        assert!(IS_NEVER_SENT.contains(&name), "{name}");
    }
}

/// A guest asks for nothing whose answer it would not be sent, and is
/// sent no request of the daemon that it may not answer.
#[test]
fn the_two_directions_fit_together() {
    for (request, answer) in [
        ("ListSessions", "SessionList"),
        ("Attach", "Attached"),
        ("Intent", "IntentResult"),
        ("HistoryRequest", "HistoryPage"),
        ("BlobRequest", "BlobChunk"),
        ("CommandsRequest", "CommandsReply"),
        ("Ping", "Pong"),
        ("ControlOpen", "ControlOpened"),
        ("PaneSend", "PaneSent"),
        ("PaneCapture", "PaneCaptured"),
        ("PaneRead", "PaneRows"),
        ("PaneWait", "PaneWaited"),
        ("PaneRun", "PaneRan"),
        ("CallCancel", "CallError"),
        ("TreeRequest", "SessionTree"),
        ("PanePeek", "PanePeeked"),
        ("TreeRequest2", "SessionTree2"),
        ("PaneCapture2", "PaneCaptured2"),
        ("PaneInput", "PaneInputDone"),
        ("PanePaste", "PaneSent"),
        ("ScreenWatch", "ScreenFrame"),
        ("ScreenWatch", "ScreenGone"),
        ("StatsSubscribe", "HostStats"),
    ] {
        assert!(MAY_SEND.contains(&request), "{request}");
        assert!(IS_SENT.contains(&answer), "{answer}");
    }
    for (request, answer) in [
        ("ClipboardRead", "ClipboardAnswer"),
        ("ConfirmRequest", "ConfirmAnswer"),
        ("EventNotice", "EventsSubscribe"),
        ("Created", "NewSession"),
        ("Profiles", "ListProfiles"),
        ("ManageDone", "ManageLayout"),
        ("Created2", "NewSession2"),
        ("ForgetDone", "ForgetDormant"),
        ("SessionBuilt", "NewSessionLayout"),
        ("SessionBuilt", "NewSessionLayout2"),
        ("SessionBuilt", "BreakTab"),
        ("MovedIn", "MoveIn"),
        ("MovedIn", "BreakPane"),
        ("RaiseDone", "RaiseView"),
        ("RaiseAsked", "RaiseView"),
    ] {
        assert!(IS_NEVER_SENT.contains(&request), "{request}");
        assert!(MAY_NOT_SEND.contains(&answer), "{answer}");
    }
    // Tokens are the owner's: a guest and a control connection neither
    // make, list nor end one, and a guest is never sent one or a list.
    for name in ["TokenMint", "TokenList", "TokenRevoke"] {
        assert!(MAY_NOT_SEND.contains(&name), "{name}");
        assert!(!CONTROL_MAY_SEND.contains(&name), "{name}");
    }
    for name in ["TokenMinted", "TokenListed"] {
        assert!(IS_NEVER_SENT.contains(&name), "{name}");
        assert!(!CONTROL_MAY_SEND.contains(&name), "{name}");
    }
}

#[test]
fn every_intent_is_decided_for_a_guest() {
    let mut seen = BTreeSet::new();
    for i in samples::intents() {
        let text = format!("{i:?}");
        let name = text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default()
            .to_owned();
        assert!(
            INTENTS.contains(&name.as_str()) != INTENTS_REFUSED.contains(&name.as_str()),
            "{name}: name it in exactly one of the two lists"
        );
        assert_eq!(
            guest_intent_allowed(&i),
            INTENTS.contains(&name.as_str()),
            "{name}"
        );
        seen.insert(name);
    }
    assert_eq!(
        seen.len(),
        INTENTS.len() + INTENTS_REFUSED.len(),
        "{seen:?}"
    );
}
