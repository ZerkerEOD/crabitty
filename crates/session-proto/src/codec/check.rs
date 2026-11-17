//! Field caps of every message (the caps stated on the fields in `msg.rs`,
//! [`crate::text`] and [`Limits`]; spec 6.13). A decoded message over any
//! of them is refused: a hostile peer gains nothing from a long string.
//! Control and bidirectional characters are not refused here; receivers
//! sanitise text before showing it ([`crate::text::sanitize`]).
//!
//! Layout documents are not validated here: a receiver refuses an invalid
//! document whole without closing (spec 6.4), with `LayoutDoc::validate`.

use crate::intent::{Intent, IntentOutcome, Launch};
use crate::msg::{
    AttachParams, BulkMsg, ControlMsg, InputMsg, Message, PluginMsg, Presence, SessionTarget,
    StreamMsg, WatchGranted,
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
            if *magic != hermitty_brand::SESSION_PROTO_MAGIC {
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
    }
}
