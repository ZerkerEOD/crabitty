//! Field caps of every message (the caps stated on the fields in `msg.rs`,
//! [`crate::text`] and [`Limits`]; spec 6.13). A decoded message over any
//! of them is refused: a hostile peer gains nothing from a long string.
//! Control and bidirectional characters are not refused here; receivers
//! sanitise text before showing it ([`crate::text::sanitize`]).
//!
//! Layout documents are not validated here: a receiver refuses an invalid
//! document whole without closing (spec 6.4), with `LayoutDoc::validate`.

use crate::automation::{INPUT_ITEMS_MAX, ManageOp, WATCH_LIST_MAX, WATCH_PANES_MAX, check_input};
use crate::command::{CALL_MESSAGE_MAX, COMMAND_TEXT_MAX, COMMAND_TEXT_TOTAL_MAX, RECORDS_MAX};
use crate::control::{
    CAPTURE_ROWS_MAX, CAPTURE_TEXT_MAX, CONTROLS_MAX, LABEL_MAX, READ_TAIL_MAX, RUN_OUTPUT_MAX,
    SEND_MAX, TOKEN_NAME_MAX, TOKENS_MAX, WHO_MAX, WaitResult,
};
use crate::host_stats::{
    COMMAND_NAME_MAX, COMMAND_OUTPUT_MAX, HostSample, STATS_COMMANDS_MAX, STATS_DISKS_MAX,
    command_name_ok, disk_path_ok,
};
use crate::intent::{Intent, IntentOutcome, Launch};
use crate::move_in::MoveOutcome;
use crate::msg::{
    AttachParams, BrokerState, BulkMsg, ControlMsg, DialTarget, InputMsg, Message, OwnKeyOutcome,
    PairTarget, PluginMsg, Presence, SessionTarget, StreamMsg, WatchGranted,
};
use crate::overview::PEEK_CONTAINER_MAX;
use crate::sharing::{
    ROSTER_ENTRIES_MAX, ROSTER_LABEL_MAX, SHARE_ACCOUNTS_MAX, SHARE_ATTACHED_MAX, SHARE_PATH_MAX,
    SHARE_REASON_MAX, SHARE_SESSION_MAX, ShareAccountId, ShareAttachment, ShareSocket, sid_text_ok,
};
use crate::shown::{
    ACTIVATION_TOKEN_MAX, SHOWN_SESSIONS_MAX, SHOWN_VIEWS_MAX, SHOWN_VIEWS_TOTAL_MAX, ShownSession,
    activation_token_ok,
};
use crate::text::{ARG_MAX, ARGV_MAX, HOST_LABEL_MAX, MESSAGE_MAX, NAME_MAX, PATH_MAX, TITLE_MAX};
use crate::{Limits, MAX_MAX_FRAME, MIN_MAX_FRAME, ProtoError};

use super::kinds::BLOB_CHUNK_MAX;

/// A plugin id (spec 16; as on the fields).
const PLUGIN_ID_MAX: usize = 255;
/// Notification titles (spec 14.4).
const NOTIFY_TITLE_MAX: usize = 256;
/// Notification bodies.
const NOTIFY_BODY_MAX: usize = 1024;
/// Relay URLs.
const URL_MAX: usize = 2048;
/// Enrolment tokens.
const TOKEN_MAX: usize = 1024;
/// Short identifiers sent as text (event ids, host ids, key ids).
const ID_TEXT_MAX: usize = 64;
/// `saved_state_versions` in a hello.
const SAVED_STATE_VERSIONS_MAX: usize = 8;
/// `Profiles` and `RelayStatusReply.watching`.
const LIST_MAX: usize = 256;
/// `EventsSubscribe.filter`: patterns and bytes each.
const FILTER_MAX: usize = 64;
const PATTERN_MAX: usize = 256;
/// A secret's value (spec 18.3).
const SECRET_MAX: usize = 64 << 10;
/// A SEC1 uncompressed P-256 point.
const SEC1_LEN: usize = 65;
/// A fixed-form P-256 signature.
const SIG_LEN: usize = 64;
/// A broker ticket (supporter-services spec 8.4).
const TICKET_LEN: usize = 106;
/// Direct endpoints in an invitation (7.2) and their length.
const ENDPOINTS_MAX: usize = 4;
const ADDR_MAX: usize = 255;
/// A pairing URI (7.2).
const PAIR_URI_MAX: usize = 1024;
/// A join wrap (11.3).
const WRAP_MAX: usize = 256;
/// A grant (9.2).
const GRANT_MAX: usize = 2048;
/// A managed-rules document (12).
const MANAGED_DOC_MAX: usize = 1 << 20;
/// Registry entries (4.2).
const DEVICES_MAX: usize = 64;
/// An invitation's lifetime in seconds (7.1).
const INVITE_TTL: std::ops::RangeInclusive<u32> = 30..=600;
/// Missing secret names in `ManagedApplied`.
const MISSING_SECRETS_MAX: usize = 64;
/// A service's reason text (9.3).
const REASON_MAX: usize = 256;
/// The sync agent's last error.
const SYNC_ERROR_MAX: usize = 1024;
/// The three services.
const SERVICES_MAX: usize = 3;
/// A typed short code (7.6: 33 symbols and 6 hyphens; our bound).
const SHORT_CODE_MAX: usize = 64;
/// A recovery code (11.3: 85 symbols with separators; our bound).
const RECOVERY_CODE_MAX: usize = 128;
/// Named limits in `BrokerLinkStatusReply`.
const LIMITS_MAX: usize = 64;
/// The join secret `j` (11.3).
const JOIN_SECRET_LEN: usize = 32;

fn exact(what: &'static str, v: &[u8], len: usize) -> Result<(), ProtoError> {
    if v.len() == len {
        Ok(())
    } else {
        Err(ProtoError::Malformed(what))
    }
}

fn dial(t: &DialTarget) -> Result<(), ProtoError> {
    match t {
        DialTarget::Tls { addr, daemon_key } => {
            s("address", addr, ADDR_MAX)?;
            exact("daemon key", daemon_key, SEC1_LEN)
        }
        DialTarget::Broker {
            url,
            daemon_key,
            ticket,
            ..
        } => {
            s("broker URL", url, URL_MAX)?;
            exact("daemon key", daemon_key, SEC1_LEN)?;
            exact("ticket", ticket, TICKET_LEN)
        }
    }
}

fn broker_state(b: &BrokerState) -> Result<(), ProtoError> {
    match b {
        BrokerState::Refused { reason, limit } => {
            s("broker reason", reason, REASON_MAX)?;
            opt("limit name", limit.as_ref(), NAME_MAX)
        }
        BrokerState::Off
        | BrokerState::Connecting
        | BrokerState::Registered { .. }
        | BrokerState::NeedsGrant => Ok(()),
    }
}

#[allow(clippy::too_many_lines)] // one arm per Phase 6 kind
fn phase6(c: &ControlMsg) -> Result<(), ProtoError> {
    use ControlMsg as C;
    match c {
        C::PairRequest { name, .. } => s("device name", name, NAME_MAX),
        C::Paired {
            daemon_name,
            ticket,
            ..
        } => {
            s("daemon name", daemon_name, HOST_LABEL_MAX)?;
            ticket
                .as_ref()
                .map_or(Ok(()), |t| exact("ticket", t, TICKET_LEN))
        }
        C::InviteCreate { ttl_s, .. } => {
            if INVITE_TTL.contains(ttl_s) {
                Ok(())
            } else {
                Err(ProtoError::Malformed("invitation lifetime"))
            }
        }
        C::Invitation {
            endpoints,
            broker,
            uri,
            ..
        } => {
            s("pairing URI", uri, PAIR_URI_MAX)?;
            n("endpoints", endpoints.len(), ENDPOINTS_MAX)?;
            for e in endpoints {
                s("endpoint", e, ADDR_MAX)?;
            }
            if let Some(b) = broker {
                s("broker URL", &b.url, URL_MAX)?;
                exact("ticket", &b.ticket, TICKET_LEN)?;
            }
            Ok(())
        }
        C::JoinDeposit { wrap, .. } | C::JoinWrap { wrap } => n("join wrap", wrap.len(), WRAP_MAX),
        C::DeviceAdd { public, name, .. } => {
            exact("device key", public, SEC1_LEN)?;
            s("device name", name, NAME_MAX)
        }
        C::Proof { device_key, sig } => {
            exact("device key", device_key, SEC1_LEN)?;
            exact("signature", sig, SIG_LEN)
        }
        C::Devices { devices } => {
            n("devices", devices.len(), DEVICES_MAX)?;
            for d in devices {
                s("device name", &d.name, NAME_MAX)?;
                s("added by", &d.added_by, ID_TEXT_MAX)?;
            }
            Ok(())
        }
        C::DeviceSet { name, .. } => opt("device name", name.as_ref(), NAME_MAX),
        C::EnrollOverSsh {
            public, name, sig, ..
        } => {
            exact("device key", public, SEC1_LEN)?;
            s("device name", name, NAME_MAX)?;
            exact("signature", sig, SIG_LEN)
        }
        C::RotateDeviceKey {
            new_public,
            sig_new,
        } => {
            exact("device key", new_public, SEC1_LEN)?;
            exact("signature", sig_new, SIG_LEN)
        }
        C::DaemonRotation {
            next_public,
            sig_old,
            sig_next,
        } => {
            exact("daemon key", next_public, SEC1_LEN)?;
            exact("signature", sig_old, SIG_LEN)?;
            exact("signature", sig_next, SIG_LEN)
        }
        C::WatchPairedGranted {
            relay_url, host_id, ..
        } => {
            s("relay URL", relay_url, URL_MAX)?;
            s("host id", host_id, ID_TEXT_MAX)
        }
        C::PushTarget { relay_url, .. } => s("relay URL", relay_url, URL_MAX),
        C::TicketIssued { ticket, broker_url } => {
            exact("ticket", ticket, TICKET_LEN)?;
            s("broker URL", broker_url, URL_MAX)
        }
        C::Dial { target } => dial(target),
        C::PairVia { target, name, .. } => {
            s("device name", name, NAME_MAX)?;
            match target {
                PairTarget::Uri { uri } => s("pairing URI", uri, PAIR_URI_MAX),
                PairTarget::ShortCode {
                    endpoint,
                    short_code,
                } => {
                    s("endpoint", endpoint, ADDR_MAX)?;
                    s("short code", short_code, SHORT_CODE_MAX)
                }
            }
        }
        C::PairedVia { daemon_name, .. } => s("daemon name", daemon_name, HOST_LABEL_MAX),
        C::RecoveryCode { recovery_code } => s("recovery code", recovery_code, RECOVERY_CODE_MAX),
        C::SyncInviteUri { uri } | C::SyncJoin { uri } => s("join URI", uri, PAIR_URI_MAX),
        C::KnownDaemonsReply { daemons } => {
            n("known daemons", daemons.len(), LIST_MAX)?;
            for d in daemons {
                s("daemon name", &d.name, HOST_LABEL_MAX)?;
                n("endpoints", d.endpoints.len(), ENDPOINTS_MAX)?;
                for e in &d.endpoints {
                    s("endpoint", e, ADDR_MAX)?;
                }
                opt("broker URL", d.broker_url.as_ref(), URL_MAX)?;
            }
            Ok(())
        }
        C::OwnKeyRotation { results, .. } => {
            n("rotation results", results.len(), LIST_MAX)?;
            for r in results {
                s("daemon name", &r.name, HOST_LABEL_MAX)?;
                match &r.outcome {
                    OwnKeyOutcome::Unreachable { reason } | OwnKeyOutcome::Refused { reason } => {
                        s("rotation reason", reason, REASON_MAX)?;
                    }
                    OwnKeyOutcome::Rotated | OwnKeyOutcome::Already => {}
                }
            }
            Ok(())
        }
        C::BrokerLinkStatusReply {
            state,
            limits,
            last_refusal,
            error,
        } => {
            broker_state(state)?;
            n("limits", limits.len(), LIMITS_MAX)?;
            for l in limits {
                s("limit name", &l.name, ID_TEXT_MAX)?;
            }
            if let Some((reason, limit)) = last_refusal {
                s("broker reason", reason, REASON_MAX)?;
                opt("limit name", limit.as_ref(), NAME_MAX)?;
            }
            opt("broker error", error.as_ref(), REASON_MAX)
        }
        C::JoinMinted { secret, wrap } => {
            exact("join secret", secret, JOIN_SECRET_LEN)?;
            n("join wrap", wrap.len(), WRAP_MAX)
        }
        C::DaemonInfoReply {
            app_version,
            listen,
            broker,
            ..
        } => {
            s("app version", app_version, NAME_MAX)?;
            opt("listen address", listen.as_ref(), ADDR_MAX)?;
            broker.as_ref().map_or(Ok(()), broker_state)
        }
        C::ServiceSet { url, .. } => s("service URL", url, URL_MAX),
        C::ServiceStatusReply {
            url_redacted,
            reason,
            ..
        } => {
            s("service URL", url_redacted, URL_MAX)?;
            opt("service reason", reason.as_ref(), REASON_MAX)
        }
        C::GrantDeposit { grant, .. } => s("grant", grant, GRANT_MAX),
        C::GrantNeedsReply {
            daemon_key, wanted, ..
        } => {
            exact("daemon key", daemon_key, SEC1_LEN)?;
            n("services", wanted.len(), SERVICES_MAX)
        }
        C::SyncStatusReply(i) => opt("sync error", i.error.as_ref(), SYNC_ERROR_MAX),
        C::ManagedApply { doc } => s("managed rules", doc, MANAGED_DOC_MAX),
        C::ManagedApplied { missing_secrets } => {
            n(
                "missing secrets",
                missing_secrets.len(),
                MISSING_SECRETS_MAX,
            )?;
            for m in missing_secrets {
                s("secret name", m, NAME_MAX)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The shared socket's path or reason within its cap.
fn share_socket(socket: &ShareSocket) -> Result<(), ProtoError> {
    match socket {
        ShareSocket::Off => Ok(()),
        ShareSocket::Listening { path } => s("socket path", path, SHARE_PATH_MAX),
        ShareSocket::Failed { reason } => s("socket reason", reason, SHARE_REASON_MAX),
    }
}

/// One shared account's attachments within their caps.
fn share_attached(attached: &[ShareAttachment]) -> Result<(), ProtoError> {
    n("shared attachments", attached.len(), SHARE_ATTACHED_MAX)?;
    for x in attached {
        s("session name", &x.session, SHARE_SESSION_MAX)?;
    }
    Ok(())
}

fn s(what: &'static str, v: &str, max: usize) -> Result<(), ProtoError> {
    n(what, v.len(), max)
}

fn n(what: &'static str, len: usize, max: usize) -> Result<(), ProtoError> {
    if len > max {
        Err(ProtoError::TooLarge {
            what,
            limit: max as u64,
        })
    } else {
        Ok(())
    }
}

fn opt(what: &'static str, v: Option<&String>, max: usize) -> Result<(), ProtoError> {
    v.map_or(Ok(()), |v| s(what, v, max))
}

fn launch(l: &Launch) -> Result<(), ProtoError> {
    opt("profile name", l.profile.as_ref(), NAME_MAX)?;
    opt("working directory", l.cwd.as_ref(), PATH_MAX)?;
    if let Some(argv) = &l.argv {
        n("argv", argv.len(), ARGV_MAX)?;
        for a in argv {
            s("argument", a, ARG_MAX)?;
        }
    }
    Ok(())
}

fn target(t: &SessionTarget) -> Result<(), ProtoError> {
    match t {
        SessionTarget::Name(name) => s("session name", name, NAME_MAX),
        SessionTarget::MostRecent | SessionTarget::Id(_) => Ok(()),
    }
}

fn presence(p: &Presence, l: &Limits) -> Result<(), ProtoError> {
    n("visible panes", p.visible_panes.len(), l.layout_panes)
}

fn params(p: &AttachParams, l: &Limits) -> Result<(), ProtoError> {
    presence(&p.presence, l)?;
    if let Some(r) = &p.resume {
        n("resumed panes", r.panes.len(), l.layout_panes)?;
    }
    Ok(())
}

fn granted(g: &WatchGranted) -> Result<(), ProtoError> {
    s("relay URL", &g.relay_url, URL_MAX)?;
    s("host id", &g.host_id, ID_TEXT_MAX)?;
    s("host label", &g.host_label, HOST_LABEL_MAX)
}

fn intent(i: &Intent, l: &Limits) -> Result<(), ProtoError> {
    match i {
        Intent::NewTab(x) | Intent::Split { launch: x, .. } => launch(x),
        Intent::RenameTab { name, .. } => opt("tab name", name.as_ref(), TITLE_MAX),
        Intent::DragDivider { path, .. } => n("split path", path.len(), l.layout_depth),
        Intent::RenameSession { name } => s("session name", name, NAME_MAX),
        _ => Ok(()),
    }
}

fn max_frame(v: u32) -> Result<(), ProtoError> {
    if (MIN_MAX_FRAME..=MAX_MAX_FRAME).contains(&v) {
        Ok(())
    } else {
        Err(ProtoError::Malformed("max_frame outside 64 KiB to 1 MiB"))
    }
}

/// Checks every capped field of `m` under `l`.
pub fn message(m: &Message, l: &Limits) -> Result<(), ProtoError> {
    match m {
        Message::Control(c) => control(c, l),
        Message::Input(InputMsg::Input { bytes, .. }) => n("input", bytes.len(), l.input_bytes),
        Message::Stream(StreamMsg::Snapshot { container, .. }) => {
            n("snapshot", container.len(), l.snapshot_bytes)
        }
        Message::Stream(StreamMsg::Output { records, .. }) => {
            n("output records", records.len(), l.output_bytes)
        }
        Message::Stream(StreamMsg::PaneGone { .. }) => Ok(()),
        Message::Bulk(BulkMsg::HistoryPage { container, .. }) => {
            n("history page", container.len(), l.history_bytes)
        }
        Message::Bulk(BulkMsg::BlobChunk {
            offset,
            total,
            bytes,
            ..
        }) => {
            n("blob chunk", bytes.len(), BLOB_CHUNK_MAX)?;
            if *total > l.blob_bytes {
                return Err(ProtoError::TooLarge {
                    what: "blob",
                    limit: l.blob_bytes,
                });
            }
            match offset.checked_add(bytes.len() as u64) {
                Some(end) if end <= *total => Ok(()),
                _ => Err(ProtoError::Malformed("blob chunk outside its blob")),
            }
        }
        Message::Plugin(p) => match p {
            PluginMsg::ChannelOpen { plugin, name, .. } => {
                s("plugin id", plugin, PLUGIN_ID_MAX)?;
                s("channel name", name, NAME_MAX)
            }
            PluginMsg::ChannelRefused { message, .. } => s("message", message, MESSAGE_MAX),
            PluginMsg::ChannelData { bytes, .. } => {
                n("channel data", bytes.len(), l.channel_message_bytes)
            }
            PluginMsg::ChannelOpened { .. } | PluginMsg::ChannelClose { .. } => Ok(()),
        },
    }
}

#[allow(clippy::too_many_lines)] // one arm per message kind
fn control(c: &ControlMsg, l: &Limits) -> Result<(), ProtoError> {
    use ControlMsg as C;
    match c {
        C::ClientHello {
            magic,
            app_version,
            saved_state_versions,
            max_frame: mf,
            ..
        } => {
            if *magic != crabitty_brand::SESSION_PROTO_MAGIC {
                return Err(ProtoError::Malformed("hello magic"));
            }
            s("app version", app_version, NAME_MAX)?;
            n(
                "saved-state versions",
                saved_state_versions.len(),
                SAVED_STATE_VERSIONS_MAX,
            )?;
            max_frame(*mf)
        }
        C::ServerHello {
            app_version,
            host_label,
            max_frame: mf,
            ..
        } => {
            s("app version", app_version, NAME_MAX)?;
            s("host label", host_label, HOST_LABEL_MAX)?;
            max_frame(*mf)
        }
        C::Refused { message, .. } | C::Error { message, .. } => s("message", message, MESSAGE_MAX),
        C::SessionList { sessions } => {
            for x in sessions {
                s("session name", &x.name, NAME_MAX)?;
            }
            Ok(())
        }
        C::NewSession {
            name,
            launch: la,
            attach,
            ..
        } => {
            opt("session name", name.as_ref(), NAME_MAX)?;
            launch(la)?;
            attach.as_ref().map_or(Ok(()), |p| params(p, l))
        }
        C::Created { name, .. } => s("session name", name, NAME_MAX),
        C::Attach {
            target: t,
            params: p,
        } => {
            target(t)?;
            params(p, l)
        }
        C::Attached { panes, .. } => n("pane headers", panes.len(), l.layout_panes),
        C::DetachClients { target: t, .. }
        | C::KillSession { target: t }
        | C::KillIdleSession { target: t }
        | C::Resurrect { target: t }
        | C::SetSizePolicy { target: t, .. } => target(t),
        C::RenameSession { target: t, name } => {
            target(t)?;
            s("session name", name, NAME_MAX)
        }
        C::Intent { intent: i, .. } => intent(i, l),
        C::IntentResult { outcome, .. } => match outcome {
            IntentOutcome::NeedsConfirm(m) | IntentOutcome::Failed(m) => {
                s("message", m, MESSAGE_MAX)
            }
            _ => Ok(()),
        },
        C::Presence(p) => presence(p, l),
        C::Subscribe { panes, .. } | C::Unsubscribe { panes } => {
            n("panes", panes.len(), l.layout_panes)
        }
        C::TrayPreview { lines, .. } => {
            n("preview lines", lines.len(), l.preview_lines)?;
            for line in lines {
                n("preview line", line.chars().count(), l.preview_line_chars)?;
            }
            Ok(())
        }
        C::HistoryRequest { max_rows, .. } => n("history rows", *max_rows as usize, l.history_rows),
        C::ClipboardWrite { data, .. } => n("clipboard", data.len(), l.clipboard_bytes),
        C::ClipboardAnswer { data, .. } => n(
            "clipboard",
            data.as_ref().map_or(0, Vec::len),
            l.clipboard_bytes,
        ),
        C::Notify { delivery: d } => {
            s("event id", &d.event_id, ID_TEXT_MAX)?;
            s("notification title", &d.title, NOTIFY_TITLE_MAX)?;
            s("notification body", &d.body, NOTIFY_BODY_MAX)?;
            opt("plugin id", d.plugin.as_ref(), PLUGIN_ID_MAX)?;
            if d.urgency > 2 {
                return Err(ProtoError::Malformed("urgency"));
            }
            Ok(())
        }
        C::ConfirmRequest(p) => {
            s("plugin id", &p.plugin, PLUGIN_ID_MAX)?;
            s("confirmation title", &p.title, NOTIFY_TITLE_MAX)?;
            s("confirmation detail", &p.detail, MESSAGE_MAX)?;
            s("confirmation label", &p.accept, NAME_MAX)
        }
        C::Profiles { profiles } => {
            n("profiles", profiles.len(), LIST_MAX)?;
            for p in profiles {
                s("profile name", &p.name, NAME_MAX)?;
            }
            Ok(())
        }
        C::EventsSubscribe { filter } => {
            n("event filter", filter.len(), FILTER_MAX)?;
            for p in filter {
                s("event pattern", p, PATTERN_MAX)?;
            }
            Ok(())
        }
        C::EventNotice { json } => s("event", json, l.control_bytes),
        C::WatchRequest(w) => {
            if w.device_key.len() != SEC1_LEN {
                return Err(ProtoError::Malformed("device key"));
            }
            s("watcher label", &w.watcher_label, NAME_MAX)
        }
        C::WatchGranted(g) | C::WatchInstall { granted: g } => granted(g),
        C::HookCall {
            plugin,
            args,
            payload,
            ..
        } => {
            s("plugin id", plugin, PLUGIN_ID_MAX)?;
            n("hook arguments", args.len(), l.hook_args)?;
            for a in args {
                s("hook argument", a, l.hook_arg_bytes)?;
            }
            n("hook payload", payload.len(), l.hook_payload_bytes)
        }
        C::HookReply { reply } => n(
            "hook reply",
            reply.as_ref().map_or(0, Vec::len),
            l.hook_payload_bytes,
        ),
        C::IdentityKey { public, .. } => {
            if public.len() == SEC1_LEN {
                Ok(())
            } else {
                Err(ProtoError::Malformed("public key"))
            }
        }
        C::UnwatchHost { host_id } => s("host id", host_id, ID_TEXT_MAX),
        C::RelayEnroll { url, token } => {
            s("relay URL", url, URL_MAX)?;
            s("enrolment token", token, TOKEN_MAX)
        }
        C::RelayStatusReply(r) => {
            if let Some(e) = &r.enrollment {
                s("relay URL", &e.url, URL_MAX)?;
                s("key id", &e.key_id, ID_TEXT_MAX)?;
                if let crate::msg::HeartbeatResult::Failed { message, .. } = &e.last {
                    s("message", message, NOTIFY_BODY_MAX)?;
                }
            }
            n("watches", r.watching.len(), LIST_MAX)?;
            for w in &r.watching {
                s("host id", &w.host_id, ID_TEXT_MAX)?;
                s("host label", &w.host_label, HOST_LABEL_MAX)?;
                s("relay origin", &w.relay_origin, URL_MAX)?;
            }
            Ok(())
        }
        C::NotifyTest { channel } => s("channel name", channel, NAME_MAX),
        C::SecretSet { name, value } => {
            s("secret name", name, NAME_MAX)?;
            n("secret", value.len(), SECRET_MAX)
        }
        C::SecretDelete { name } => s("secret name", name, NAME_MAX),
        C::TmuxAdopt { target: t } => opt("tmux session name", t.as_ref(), NAME_MAX),
        C::LogVerdict(v) => s("message", &v.message, MESSAGE_MAX),
        C::TmuxPaneIs { session, pane } => {
            if session.is_some() == pane.is_some() {
                Ok(())
            } else {
                Err(ProtoError::Malformed("tmux pane answer"))
            }
        }
        C::Ping { .. }
        | C::Pong { .. }
        | C::Bye { .. }
        | C::Done
        | C::ListSessions { .. }
        | C::Detach
        | C::KillServer { .. }
        | C::LayoutUpdate { .. }
        | C::SessionSize { .. }
        | C::ClientArea { .. }
        | C::ViewMode(_)
        | C::IndependentFocus { .. }
        | C::PaneMeta { .. }
        | C::Ack { .. }
        | C::ResyncRequest { .. }
        | C::BlobRequest { .. }
        | C::ClipboardRead { .. }
        | C::ConfirmAnswer { .. }
        | C::ListProfiles
        | C::IdentityRequest
        | C::Unwatch { .. }
        | C::RelayStatus
        | C::TmuxPane { .. }
        | C::VerifyLog => Ok(()),
        // Phase 6 (supporter-services spec 6.4).
        C::PairRequest { .. }
        | C::Paired { .. }
        | C::InviteCreate { .. }
        | C::Invitation { .. }
        | C::InviteCancel { .. }
        | C::JoinDeposit { .. }
        | C::DeviceAdd { .. }
        | C::DeviceProof { .. }
        | C::Proof { .. }
        | C::DevicesList
        | C::Devices { .. }
        | C::DeviceSet { .. }
        | C::DeviceRevoke { .. }
        | C::EnrollNonce
        | C::Nonce { .. }
        | C::EnrollOverSsh { .. }
        | C::RotateDeviceKey { .. }
        | C::DaemonRotation { .. }
        | C::RotationAck { .. }
        | C::WatchPaired { .. }
        | C::WatchPairedGranted { .. }
        | C::PushTarget { .. }
        | C::NotifyEpoch { .. }
        | C::TicketRenew
        | C::TicketIssued { .. }
        | C::IdentityRequest2 { .. }
        | C::Dial { .. }
        | C::Dialed { .. }
        | C::DaemonInfo
        | C::DaemonInfoReply { .. }
        | C::PairVia { .. }
        | C::PairedVia { .. }
        | C::PairViaCheck { .. }
        | C::RotateDaemonKey { .. }
        | C::DaemonKeyRotation { .. }
        | C::SyncNow
        | C::SyncRotate
        | C::SyncRecovery
        | C::RecoveryCode { .. }
        | C::SyncInvite
        | C::SyncInviteUri { .. }
        | C::SyncJoin { .. }
        | C::RotateRoute
        | C::KnownDaemons
        | C::KnownDaemonsReply { .. }
        | C::RotateOwnKey { .. }
        | C::OwnKeyRotation { .. }
        | C::BrokerLinkStatus
        | C::BrokerLinkStatusReply { .. }
        | C::JoinMint { .. }
        | C::JoinMinted { .. }
        | C::DeviceLeave
        | C::NotifyEpochAck { .. }
        | C::WhereAmI
        | C::Here { .. }
        | C::Nowhere
        | C::ServiceSet { .. }
        | C::ServiceClear { .. }
        | C::ServiceStatus { .. }
        | C::ServiceStatusReply { .. }
        | C::GrantDeposit { .. }
        | C::GrantNeeds
        | C::GrantNeedsReply { .. }
        | C::SyncStatus
        | C::SyncStatusReply(_)
        | C::JoinFetch { .. }
        | C::JoinWrap { .. }
        | C::ManagedApply { .. }
        | C::ManagedApplied { .. } => phase6(c),
        // Command records (session-control 2.5, 5.9). `max` and `after`
        // are plain numbers: a value out of range is the daemon's to
        // refuse with `CallError`, not a reason to close.
        C::CommandsRequest { .. } | C::CallCancel { .. } => Ok(()),
        C::CommandsReply { records, .. } => {
            n("command records", records.len(), RECORDS_MAX)?;
            let mut total = 0usize;
            for r in records {
                opt("command text", r.command.as_ref(), COMMAND_TEXT_MAX)?;
                opt("command folder", r.cwd.as_ref(), COMMAND_TEXT_MAX)?;
                total += r.command.as_ref().map_or(0, String::len);
                total += r.cwd.as_ref().map_or(0, String::len);
            }
            n("command record text", total, COMMAND_TEXT_TOTAL_MAX)
        }
        C::CallError { message, .. } => s("call error message", message, CALL_MESSAGE_MAX),
        // The control calls (session-control 4, 5). Numbers a caller
        // chooses (`max_rows`, `max_bytes`, a row count, the rights asked
        // for) are the daemon's to clamp or refuse with an answer, not a
        // reason to close.
        C::ControlOpen { session, label, .. } => {
            target(session)?;
            s("control label", label, LABEL_MAX)
        }
        C::ControlOpened { name, .. } => s("session name", name, NAME_MAX),
        C::PaneSend { bytes, .. } => n("send", bytes.len(), SEND_MAX),
        C::PaneSent { .. } | C::PaneCapture { .. } | C::ControlKick { .. } => Ok(()),
        C::PaneCaptured { rows, .. } => {
            n("captured rows", rows.len(), CAPTURE_ROWS_MAX)?;
            let mut total = 0usize;
            for r in rows {
                total = total.saturating_add(r.text.len());
            }
            n("captured text", total, CAPTURE_TEXT_MAX)
        }
        // What a caller asks of a pane (conditions, a text to look for, a
        // command line) is bounded by the message's cap and answered by the
        // daemon with `CallError` when it is not allowed.
        C::PaneRead { .. } | C::PaneWait { .. } | C::PaneRun { .. } => Ok(()),
        C::PaneRows { rows, tail, .. } => {
            n("read rows", rows.len(), CAPTURE_ROWS_MAX)?;
            let mut total = 0usize;
            for r in rows {
                total = total.saturating_add(r.text.len());
            }
            n("read text", total, CAPTURE_TEXT_MAX)?;
            opt("read tail", tail.as_ref(), READ_TAIL_MAX)
        }
        C::PaneWaited { result, .. } => match result {
            WaitResult::CommandEnded(r) => {
                opt("command text", r.command.as_ref(), COMMAND_TEXT_MAX)?;
                opt("command folder", r.cwd.as_ref(), COMMAND_TEXT_MAX)
            }
            _ => Ok(()),
        },
        C::PaneRan { output, .. } => s("run output", output, RUN_OUTPUT_MAX),
        C::ControlNotice { controls, .. } => {
            n("control attachments", controls.len(), CONTROLS_MAX)?;
            for c in controls {
                s("control label", &c.label, LABEL_MAX)?;
                opt("token name", c.token.as_ref(), TOKEN_NAME_MAX)?;
                opt("control peer name", c.who.as_ref(), WHO_MAX)?;
            }
            Ok(())
        }
        // Tokens (session-control 6.2). What a name may hold, the rights
        // and the life are the daemon's to refuse with an answer.
        C::TokenMint { name, session, .. } => {
            s("token name", name, TOKEN_NAME_MAX)?;
            opt("session name", session.as_ref(), NAME_MAX)
        }
        C::TokenMinted { name, .. } | C::TokenRevoke { name } => {
            s("token name", name, TOKEN_NAME_MAX)
        }
        C::TokenList => Ok(()),
        C::TokenListed { tokens } => {
            n("tokens", tokens.len(), TOKENS_MAX)?;
            for t in tokens {
                s("token name", &t.name, TOKEN_NAME_MAX)?;
                opt("session name", t.session.as_ref(), NAME_MAX)?;
            }
            Ok(())
        }
        // Sharing (feature SHARING).
        C::SharingStatusRequest => Ok(()),
        C::SharingStatus { socket, accounts } => {
            share_socket(socket)?;
            n("shared accounts", accounts.len(), SHARE_ACCOUNTS_MAX)?;
            for a in accounts {
                share_attached(&a.attached)?;
            }
            Ok(())
        }
        // The digest has its length by its type; only the receiver
        // compares it.
        C::SharingStatus2 { socket, accounts }
        | C::SharingStatus3 {
            socket, accounts, ..
        } => {
            share_socket(socket)?;
            n("shared accounts", accounts.len(), SHARE_ACCOUNTS_MAX)?;
            for a in accounts {
                if let ShareAccountId::Sid(sid) = &a.id
                    && !sid_text_ok(sid)
                {
                    return Err(ProtoError::Malformed("shared account identifier"));
                }
                share_attached(&a.attached)?;
            }
            Ok(())
        }
        // Who is attached (feature ROSTER).
        C::Roster { entries, .. } => {
            n("roster entries", entries.len(), ROSTER_ENTRIES_MAX)?;
            for e in entries {
                s("roster label", &e.label, ROSTER_LABEL_MAX)?;
            }
            Ok(())
        }
        // The overview (feature OVERVIEW). The request's numbers are the
        // daemon's to answer; the tree and the screen have their caps.
        C::TreeRequest { .. } | C::PanePeek { .. } => Ok(()),
        C::SessionTree { sessions, .. } => {
            for x in sessions {
                x.check(l)?;
            }
            Ok(())
        }
        C::PanePeeked { container, .. } => n("peek container", container.len(), PEEK_CONTAINER_MAX),
        // Programs that drive sessions (feature AUTOMATION). Numbers the
        // daemon answers (a grace over its cap, a size, an interval) are
        // its to refuse with an answer; lists and strings have their caps.
        C::ManageLayout { op, .. } => match op {
            ManageOp::NewTab {
                launch: x, title, ..
            } => {
                launch(x)?;
                opt("tab name", title.as_ref(), TITLE_MAX)
            }
            ManageOp::Split { launch: x, .. } => launch(x),
            ManageOp::ClosePane { .. }
            | ManageOp::CloseTab { .. }
            | ManageOp::CloseSession { .. }
            | ManageOp::PaneToTab { .. }
            | ManageOp::JoinPane { .. }
            | ManageOp::SwapPane { .. } => Ok(()),
        },
        C::ManageDone { .. } | C::TreeRequest2 { .. } | C::PaneCapture2 { .. } => Ok(()),
        C::SessionTree2 { sessions, .. } => {
            for x in sessions {
                x.check(l)?;
            }
            Ok(())
        }
        C::PaneCaptured2 { part, .. } => part.check(),
        C::NewSession2 {
            name, launch: x, ..
        } => {
            opt("session name", name.as_ref(), NAME_MAX)?;
            launch(x)
        }
        C::Created2 { name, .. } | C::ForgetDone { name, .. } => s("session name", name, NAME_MAX),
        C::ForgetDormant { target: t } => target(t),
        C::PaneInput { items, .. } => check_input(items),
        C::PanePaste { text, .. } => {
            if text.is_empty() {
                return Err(ProtoError::Malformed("an empty paste"));
            }
            n("paste text", text.len(), crate::automation::PASTE_TEXT_MAX)
        }
        C::PaneInputDone { lossy, .. } => n("input items", lossy.len(), INPUT_ITEMS_MAX),
        C::ScreenWatch { panes, .. } => n("watched panes", panes.len(), WATCH_PANES_MAX),
        C::ScreenAck { .. } | C::ScreenGone { .. } => Ok(()),
        C::ScreenFrame { changed, part, .. } => {
            n(
                "changed rows",
                changed.as_ref().map_or(0, Vec::len),
                WATCH_LIST_MAX,
            )?;
            part.check()
        }
        C::ScreenUnwatch { panes, .. } => n("unwatched panes", panes.len(), WATCH_LIST_MAX),
        // A window as a session (feature CLIENT_ENV). The document of
        // `NewSessionLayout` is validated by the daemon, which refuses an
        // invalid one whole with an answer (as every layout document).
        C::ClientEnv { vars } => crate::window_session::check_env(vars),
        C::NewSessionLayout { name, launches, .. } => {
            opt("session name", name.as_ref(), NAME_MAX)?;
            n(
                "pane launches",
                launches.len(),
                l.layout_panes.saturating_add(l.layout_tray),
            )?;
            for x in launches {
                launch(x)?;
            }
            Ok(())
        }
        C::SessionBuilt {
            name, tabs, panes, ..
        } => {
            s("session name", name, NAME_MAX)?;
            n("tabs", tabs.len(), l.layout_tabs)?;
            n(
                "panes",
                panes.len(),
                l.layout_panes.saturating_add(l.layout_tray),
            )
        }
        C::BreakTab { name, .. } => opt("session name", name.as_ref(), NAME_MAX),
        C::NewSessionLayout2 {
            name,
            launches,
            preludes,
            ..
        } => {
            opt("session name", name.as_ref(), NAME_MAX)?;
            let most = l.layout_panes.saturating_add(l.layout_tray);
            n("pane launches", launches.len(), most)?;
            n("pane preludes", preludes.len(), most)?;
            for x in launches {
                launch(x)?;
            }
            crate::window_session::check_preludes(preludes)
        }
        // Bring here (feature MOVE_IN). Who may move what is the daemon's
        // to answer; names, sentences and lists have their caps.
        C::MoveIn { .. } => Ok(()),
        C::MovedIn { outcome, .. } => move_outcome(outcome, l),
        C::SessionMerged { into_name, .. } => s("session name", into_name, NAME_MAX),
        C::BreakPane { name, .. } => opt("session name", name.as_ref(), NAME_MAX),
        // Who shows a session (feature SHOWN).
        C::ClientPlace { .. } | C::RaiseDone { .. } => Ok(()),
        C::SessionShown { sessions } => shown(sessions),
        C::RaiseView { token, .. } | C::RaiseAsked { token, .. } => {
            token.as_deref().map_or(Ok(()), activation_token)
        }
        // Figures of the session's machine (feature HOST_STATS). The period
        // and the figure bits are the daemon's to clamp and ignore.
        C::StatsSubscribe {
            disks, commands, ..
        } => {
            n("disks", disks.len(), STATS_DISKS_MAX)?;
            for d in disks {
                s("disk path", d, PATH_MAX)?;
                if !disk_path_ok(d) {
                    return Err(ProtoError::Malformed("disk path"));
                }
            }
            n("commands", commands.len(), STATS_COMMANDS_MAX)?;
            for name in commands {
                command_name(name)?;
            }
            Ok(())
        }
        C::StatsUnsubscribe => Ok(()),
        C::HostStats(sample) => host_sample(sample),
        // Whether the daemon could read its config file (feature
        // CONFIG_STATE).
        C::ConfigWatch => Ok(()),
        C::ConfigState { problem } => opt("config problem", problem.as_ref(), MESSAGE_MAX),
        // Panes connected with ssh (feature REMOTE_MARKS): an intent that
        // opens a pane, and the connection's facts within their caps.
        C::IntentSsh {
            intent: i, remote, ..
        } => {
            if !matches!(i, Intent::NewTab(_) | Intent::Split { .. }) {
                return Err(ProtoError::Malformed("an ssh intent opens a pane"));
            }
            intent(i, l)?;
            match remote.bounds_error() {
                Some(what) => Err(ProtoError::Malformed(what)),
                None => Ok(()),
            }
        }
        // The connections of the panes of a session layout: at most one
        // per launch, each within its caps.
        C::LayoutRemotes { remotes } => {
            if remotes.len() > crate::remote::LAYOUT_REMOTES_MAX {
                return Err(ProtoError::Malformed("too many layout connections"));
            }
            for (i, remote) in remotes {
                if *i as usize >= crate::remote::LAYOUT_REMOTES_MAX {
                    return Err(ProtoError::Malformed("a layout connection's launch"));
                }
                if let Some(what) = remote.bounds_error() {
                    return Err(ProtoError::Malformed(what));
                }
            }
            Ok(())
        }
    }
}

/// A move's outcome within its caps.
fn move_outcome(o: &MoveOutcome, l: &Limits) -> Result<(), ProtoError> {
    match o {
        MoveOutcome::Done {
            name, tabs, panes, ..
        } => {
            s("session name", name, NAME_MAX)?;
            n("tabs", tabs.len(), l.layout_tabs)?;
            n(
                "panes",
                panes.len(),
                l.layout_panes.saturating_add(l.layout_tray),
            )
        }
        MoveOutcome::NeedsConfirm(text) | MoveOutcome::Refused { text, .. } => {
            s("message", text, MESSAGE_MAX)
        }
    }
}

/// The views of `SessionShown` within their caps, every view of a peer
/// from another account without process, window or raise.
fn shown(sessions: &[ShownSession]) -> Result<(), ProtoError> {
    n("shown sessions", sessions.len(), SHOWN_SESSIONS_MAX)?;
    let mut total = 0usize;
    for x in sessions {
        n("views", x.views.len(), SHOWN_VIEWS_MAX)?;
        total = total.saturating_add(x.views.len());
        if x.views.iter().any(|v| !v.guest_rule_kept()) {
            return Err(ProtoError::Malformed("a guest's view with its place"));
        }
    }
    n("views", total, SHOWN_VIEWS_TOTAL_MAX)
}

/// An activation token: 1 to 256 bytes of printable ASCII.
fn activation_token(t: &str) -> Result<(), ProtoError> {
    s("activation token", t, ACTIVATION_TOKEN_MAX)?;
    if activation_token_ok(t) {
        Ok(())
    } else {
        Err(ProtoError::Malformed("activation token"))
    }
}

/// A command's name: a short identifier.
fn command_name(c: &str) -> Result<(), ProtoError> {
    s("command name", c, COMMAND_NAME_MAX)?;
    if command_name_ok(c) {
        Ok(())
    } else {
        Err(ProtoError::Malformed("command name"))
    }
}

/// A sample within its caps; a share, a charge or a disk's place out of
/// range is malformed.
fn host_sample(x: &HostSample) -> Result<(), ProtoError> {
    if x.cpu_permille.is_some_and(|p| p > 1000) {
        return Err(ProtoError::Malformed("processor share"));
    }
    if x.battery.is_some_and(|b| b.percent > 100) {
        return Err(ProtoError::Malformed("battery charge"));
    }
    n("disks", x.disks.len(), STATS_DISKS_MAX)?;
    if x.disks
        .iter()
        .any(|d| usize::from(d.index) >= STATS_DISKS_MAX)
    {
        return Err(ProtoError::Malformed("disk index"));
    }
    n("commands", x.commands.len(), STATS_COMMANDS_MAX)?;
    for (name, out) in &x.commands {
        command_name(name)?;
        s("command output", out, COMMAND_OUTPUT_MAX)?;
    }
    Ok(())
}
