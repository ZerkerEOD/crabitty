//! The API 1.1 exports as both tiers see them: the host keeps the Rust
//! shapes of `plugin_rpc::remote` (the service RPC's encoding) and
//! converts them to and from the component bindings here, field by field.
//! Plus [`run_ext`]: the worker side of hook, channel and notification
//! calls, the same for components and services.

use std::sync::atomic::Ordering;

use crabitty_core::plugins::{ChannelEnd, RemoteRequest};
use crabitty_plugin_rpc::remote as rr;

use crate::activation::Failure;
use crate::bindings::plugin::exports::crabitty::plugin::{
    capture_guest as kg, channels_guest as cg, events2_guest as eg, hooks_guest as hg,
    notify_channel as ng, terminal2_guest as tg,
};
use crate::env::{PluginShared, lock};
use crate::remote::MAX_HOOK_BYTES;
use crate::worker::{Call, Guest};
use crabitty_plugin_rpc::capture as rc;

/// [`rr::HookCall`] for a component.
pub fn hook_call(c: &rr::HookCall) -> hg::HookCall {
    hg::HookCall {
        call_id: c.call_id,
        hook: c.hook.clone(),
        args: c.args.clone(),
        payload: c.payload.clone(),
        pane: c.pane,
        verified: c.verified,
    }
}

/// A component's hook answer.
pub fn hook_reply(r: hg::HookReply) -> rr::HookReply {
    match r {
        hg::HookReply::Done(b) => rr::HookReply::Done(b),
        hg::HookReply::Pending => rr::HookReply::Pending,
        hg::HookReply::None => rr::HookReply::None,
    }
}

/// [`rr::ChannelEvent`] for a component.
pub fn channel_event(e: &rr::ChannelEvent) -> cg::ChannelEvent {
    match e {
        rr::ChannelEvent::Opened(o) => cg::ChannelEvent::Opened(cg::ChannelOpened {
            chan: o.chan,
            client: o.client,
            role: match o.role {
                rr::ClientRole::ReadWrite => cg::ClientRole::ReadWrite,
                rr::ClientRole::ReadOnly => cg::ClientRole::ReadOnly,
            },
            name: o.name.clone(),
        }),
        rr::ChannelEvent::Data(c, b) => cg::ChannelEvent::Data((*c, b.clone())),
        rr::ChannelEvent::Closed(c, why) => cg::ChannelEvent::Closed((
            *c,
            match why {
                rr::CloseReason::Normal => cg::CloseReason::Normal,
                rr::CloseReason::Refused => cg::CloseReason::Refused,
                rr::CloseReason::PluginGone => cg::CloseReason::PluginGone,
                rr::CloseReason::Limit => cg::CloseReason::Limit,
                rr::CloseReason::Detached => cg::CloseReason::Detached,
            },
        )),
    }
}

/// The core's close reason on the wire of `channels-guest`.
pub fn close_reason(e: ChannelEnd) -> rr::CloseReason {
    match e {
        ChannelEnd::Normal => rr::CloseReason::Normal,
        ChannelEnd::Refused | ChannelEnd::NotRunning => rr::CloseReason::Refused,
        ChannelEnd::PluginGone => rr::CloseReason::PluginGone,
        ChannelEnd::Limit => rr::CloseReason::Limit,
        ChannelEnd::Detached => rr::CloseReason::Detached,
    }
}

/// [`rr::BusEvent`] for a component.
pub fn bus_event(e: &rr::BusEvent) -> eg::BusEvent {
    eg::BusEvent {
        id: e.id.clone(),
        event_type: e.event_type.clone(),
        time: e.time,
        origin: e.origin.clone(),
        envelope_json: e.envelope_json.clone(),
    }
}

fn kinds2(bits: u8) -> tg::Kinds2 {
    let mut k = tg::Kinds2::empty();
    for (b, f) in [
        (rr::Kinds2::COMMAND_STARTED, tg::Kinds2::COMMAND_STARTED),
        (rr::Kinds2::RECORDING_RESIZED, tg::Kinds2::RECORDING_RESIZED),
        (rr::Kinds2::DETAILED_LOSS, tg::Kinds2::DETAILED_LOSS),
        (rr::Kinds2::CAPABILITY_USE, tg::Kinds2::CAPABILITY_USE),
    ] {
        if bits & b != 0 {
            k |= f;
        }
    }
    k
}

/// [`rr::TerminalEvent`] for a component.
pub fn terminal_event(e: &rr::TerminalEvent) -> tg::TerminalEvent {
    match e {
        rr::TerminalEvent::CommandStarted(c) => {
            tg::TerminalEvent::CommandStarted(tg::CommandStart {
                pane: c.pane,
                tab: c.tab,
                window: c.window,
                command_line: c.command_line.clone(),
                cwd: c.cwd.clone(),
                started: c.started,
            })
        }
        rr::TerminalEvent::RecordingResized(x) => {
            tg::TerminalEvent::RecordingResized(tg::RecordingResize {
                pane: x.pane,
                offset_ms: x.offset_ms,
                rows: x.rows,
                cols: x.cols,
            })
        }
        rr::TerminalEvent::Lost(l) => tg::TerminalEvent::Lost(tg::LostDetail {
            kinds: crate::events::kinds(l.kinds.0),
            kinds2: kinds2(l.kinds2.0),
            count: l.count,
            reason: match l.reason {
                rr::LossReason::QueueFull => tg::LossReason::QueueFull,
                rr::LossReason::PluginInactive => tg::LossReason::PluginInactive,
                rr::LossReason::HostLimit => tg::LossReason::HostLimit,
            },
        }),
        rr::TerminalEvent::CapabilitySummary(list) => tg::TerminalEvent::CapabilitySummary(
            list.iter()
                .map(|u| tg::CapabilityUse {
                    plugin: u.plugin.clone(),
                    capability: u.capability.clone(),
                    used: u.used,
                    denied: u.denied,
                    first: u.first,
                    last: u.last,
                })
                .collect(),
        ),
    }
}

/// Rough size of a capture event (the queue's byte bound).
pub fn capture_size(e: &rc::CaptureEvent) -> usize {
    let o = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    match e {
        rc::CaptureEvent::Begin(b) => {
            160 + b.run.len()
                + o(&b.session_name)
                + o(&b.window_title)
                + o(&b.tab_title)
                + o(&b.command)
                + o(&b.cwd)
                + o(&b.host)
                + o(&b.profile)
                + o(&b.user)
        }
        rc::CaptureEvent::Data(d) => 32 + d.bytes.len(),
        rc::CaptureEvent::Cut(c) => 32 + c.sgr.len(),
        rc::CaptureEvent::End(x) => 64 + x.typed_by.iter().map(|t| t.len() + 8).sum::<usize>(),
        rc::CaptureEvent::Elevated(x) => 48 + x.how.len() + o(&x.by),
        rc::CaptureEvent::Slice(x) => 48 + x.run.len(),
        _ => 48,
    }
}

/// [`rc::CaptureEvent`] for a component.
pub fn capture_event(e: &rc::CaptureEvent) -> kg::CaptureEvent {
    match e {
        rc::CaptureEvent::Begin(b) => kg::CaptureEvent::Begin(kg::CommandBegin {
            capture: b.capture,
            run: b.run.clone(),
            pane: b.pane,
            tab: b.tab,
            window: b.window,
            cmd: b.cmd,
            session: b.session,
            session_name: b.session_name.clone(),
            window_title: b.window_title.clone(),
            tab_title: b.tab_title.clone(),
            command: b.command.clone(),
            cwd: b.cwd.clone(),
            host: b.host.clone(),
            profile: b.profile.clone(),
            user: b.user.clone(),
            started: b.started,
            cols: b.cols,
            rows: b.rows,
        }),
        rc::CaptureEvent::Data(d) => kg::CaptureEvent::Data(kg::OutputData {
            capture: d.capture,
            pane: d.pane,
            ms: d.ms,
            bytes: d.bytes.clone(),
        }),
        rc::CaptureEvent::Cut(c) => kg::CaptureEvent::Cut(kg::OutputCut {
            capture: c.capture,
            pane: c.pane,
            skipped: c.skipped,
            sgr: c.sgr.clone(),
        }),
        rc::CaptureEvent::Fullscreen(f) => kg::CaptureEvent::Fullscreen(kg::FullscreenSpan {
            capture: f.capture,
            pane: f.pane,
            ms: f.ms,
            bytes: f.bytes,
        }),
        rc::CaptureEvent::Resize(r) => kg::CaptureEvent::Resize(kg::PaneResize {
            capture: r.capture,
            pane: r.pane,
            cols: r.cols,
            rows: r.rows,
        }),
        rc::CaptureEvent::End(x) => kg::CaptureEvent::End(kg::CommandEnd {
            capture: x.capture,
            pane: x.pane,
            state: match x.state {
                rc::EndState::Finished => kg::EndState::Finished,
                rc::EndState::Superseded => kg::EndState::Superseded,
                rc::EndState::PaneExited => kg::EndState::PaneExited,
            },
            exit: x.exit,
            finished: x.finished,
            total_bytes: x.total_bytes,
            typed_by: x.typed_by.clone(),
        }),
        rc::CaptureEvent::Elevated(x) => kg::CaptureEvent::Elevated(kg::Elevation {
            capture: x.capture,
            pane: x.pane,
            how: x.how.clone(),
            by: x.by.clone(),
        }),
        rc::CaptureEvent::Slice(x) => kg::CaptureEvent::Slice(kg::SliceBegin {
            capture: x.capture,
            pane: x.pane,
            run: x.run.clone(),
            started: x.started,
            cols: x.cols,
            rows: x.rows,
        }),
        rc::CaptureEvent::SliceEnd(x) => kg::CaptureEvent::SliceEnd(kg::SliceFinish {
            capture: x.capture,
            pane: x.pane,
            finished: x.finished,
            total_bytes: x.total_bytes,
        }),
        rc::CaptureEvent::Lost(x) => kg::CaptureEvent::Lost(kg::LostOutput {
            pane: x.pane,
            capture: x.capture,
            bytes: x.bytes,
        }),
    }
}

/// [`rr::Delivery`] for a component.
pub fn delivery(d: &rr::Delivery) -> ng::Delivery {
    ng::Delivery {
        event_id: d.event_id.clone(),
        channel: d.channel.clone(),
        kind: d.kind.clone(),
        options_json: d.options_json.clone(),
        secret: d.secret.clone(),
        text: d.text.clone(),
        envelope_json: d.envelope_json.clone(),
        attempt: d.attempt,
    }
}

/// A component's `deliver` answer, bounded (receipt 256 bytes, message
/// 1 KiB, both plain text).
pub fn delivered(
    r: Result<ng::Delivered, ng::DeliveryError>,
) -> Result<rr::Delivered, rr::DeliveryError> {
    bound_delivered(match r {
        Ok(d) => Ok(rr::Delivered { receipt: d.receipt }),
        Err(e) => Err(rr::DeliveryError {
            retryable: e.retryable,
            message: e.message,
        }),
    })
}

/// Bounds what a plugin answered to `deliver` before it reaches the event
/// log.
pub fn bound_delivered(
    r: Result<rr::Delivered, rr::DeliveryError>,
) -> Result<rr::Delivered, rr::DeliveryError> {
    match r {
        Ok(d) => Ok(rr::Delivered {
            receipt: d.receipt.map(|s| crate::sanitize::line(&s, 256)),
        }),
        Err(e) => Err(rr::DeliveryError {
            retryable: e.retryable,
            message: crate::sanitize::line(&e.message, 1024),
        }),
    }
}

/// Runs an API 1.1 call on a worker (both tiers): hooks resolve their
/// pending entry, channels report opened or refused to the process,
/// notification calls answer their caller. `Err` is the instance's
/// failure (the caller reports it; teardown answers every pending hook
/// with "no decision").
pub(crate) fn run_ext(
    shared: &PluginShared,
    inst: &mut dyn Guest,
    call: &Call,
) -> Result<(), Failure> {
    match call {
        Call::Hook(h) => {
            let r = inst.on_hook(h)?;
            let answer = match r {
                Some(rr::HookReply::Pending) => return Ok(()),
                Some(rr::HookReply::Done(b)) if b.len() <= MAX_HOOK_BYTES => Some(b),
                Some(rr::HookReply::Done(_)) => {
                    shared.log.host("on-hook: a reply over 1 MiB was dropped");
                    None
                }
                Some(rr::HookReply::None) | None => None,
            };
            if let Some(p) = lock(&shared.ext.hooks).remove(&h.call_id) {
                p.reply.send(answer);
            }
            Ok(())
        }
        Call::Channel(e) => {
            if let rr::ChannelEvent::Data(chan, _) = e
                && !lock(&shared.ext.channels)
                    .get(chan)
                    .is_some_and(|c| c.open && !c.read_only)
            {
                // Never deliver a read-only client's message, nor one for
                // a channel the plugin does not have open.
                return Ok(());
            }
            // The channel is open before the plugin's `opened` handler
            // runs, so `channels.send` works inside it; the other side
            // learns it opened first, and that it closed if the plugin
            // turns out not to take channels.
            let opening = match e {
                rr::ChannelEvent::Opened(o) => {
                    let mut chans = lock(&shared.ext.channels);
                    match chans.get_mut(&o.chan) {
                        Some(c) => {
                            c.open = true;
                            drop(chans);
                            shared
                                .env
                                .push_remote(RemoteRequest::ChannelOpened { chan: o.chan });
                            Some((o.chan, true))
                        }
                        None => Some((o.chan, false)),
                    }
                }
                _ => None,
            };
            let r = inst.on_channel(e);
            if let Some((chan, known)) = opening {
                let has = matches!(r, Ok(true));
                if !(has && known) {
                    lock(&shared.ext.channels).remove(&chan);
                    if matches!(r, Ok(false)) {
                        shared.log.host(
                            "a channel was opened, but the plugin does not export channels-guest",
                        );
                    }
                    shared.env.push_remote(RemoteRequest::ChannelClosed {
                        chan,
                        reason: ChannelEnd::Refused,
                    });
                }
            }
            r.map(|_| ())
        }
        Call::NotifyValidate {
            kind,
            options,
            reply,
        } => match inst.notify_validate(kind, options) {
            Ok(r) => {
                reply.send(r.unwrap_or_else(|| {
                    Err("the plugin does not provide notification channels".into())
                }));
                Ok(())
            }
            Err(f) => {
                reply.send(Err(format!("the plugin stopped: {}", f.message())));
                Err(f)
            }
        },
        Call::NotifyDeliver {
            delivery,
            net,
            reply,
        } => {
            *lock(&shared.ext.net_call) = (**net).clone();
            let r = inst.notify_deliver(delivery);
            *lock(&shared.ext.net_call) = crate::net::CallNet::default();
            match r {
                Ok(r) => {
                    reply.send(r.map(bound_delivered).unwrap_or_else(|| {
                        Err(rr::DeliveryError {
                            retryable: false,
                            message: "the plugin does not provide notification channels".into(),
                        })
                    }));
                    Ok(())
                }
                Err(f) => {
                    reply.send(Err(rr::DeliveryError {
                        retryable: true,
                        message: format!("the plugin stopped: {}", f.message()),
                    }));
                    Err(f)
                }
            }
        }
        _ => Ok(()),
    }
}

/// Delivers the queued API 1.1 events of an instance: bus events, then
/// `terminal2` events. Returns whether more are queued.
pub(crate) fn deliver_ext(shared: &PluginShared, inst: &mut dyn Guest) -> Result<bool, Failure> {
    let ext = &shared.ext;
    // Each batch is taken in a statement of its own: a queue's lock held
    // over the call below would be taken a second time by the same thread
    // when the plugin lacks the export (the queue is cleared then), and
    // the host thread, which looks into these queues, would wait for ever.
    let batch = lock(&ext.bus).take_batch();
    if let Some(batch) = batch {
        let list: Vec<rr::BusEvent> = batch.events;
        if !list.is_empty() || batch.lost > 0 {
            let had = inst.on_bus_events(&list, batch.lost)?;
            if !had {
                ext.no_bus_export.store(true, Ordering::Release);
                lock(&ext.bus).clear();
                lock(&ext.bus_patterns).clear();
            }
        }
    }
    let batch = lock(&ext.t2_events).take_batch();
    if let Some(batch) = batch {
        let mut list = Vec::with_capacity(batch.events.len() + 1);
        if batch.lost > 0 {
            list.push(rr::TerminalEvent::Lost(rr::LostDetail {
                kinds: rr::Kinds(0),
                kinds2: rr::Kinds2(batch.lost_kinds),
                count: batch.lost,
                reason: rr::LossReason::QueueFull,
            }));
        }
        let commands = batch
            .events
            .iter()
            .any(|e| matches!(e, rr::TerminalEvent::CommandStarted(_)));
        list.extend(batch.events);
        if !list.is_empty() {
            if commands {
                shared.env.services.capability_log.record(
                    &shared.id,
                    "terminal.commands",
                    "events",
                );
            }
            let had = inst.on_terminal_events(&list)?;
            if !had {
                ext.no_t2_export.store(true, Ordering::Release);
                lock(&ext.t2_events).clear();
            }
        }
    }
    // Capture events (API 1.3): a batch of at most 256 events (the queue
    // holds at most 1 MiB); what the queue dropped is a `commands` loss.
    let batch = lock(&ext.capture).take_batch();
    let capture_lost = if let Some(batch) = batch {
        if !batch.events.is_empty() {
            let (commands, bytes) = batch.events.iter().fold((false, false), |(c, b), e| {
                let cmd = matches!(
                    e,
                    rc::CaptureEvent::Begin(_)
                        | rc::CaptureEvent::End(_)
                        | rc::CaptureEvent::Elevated(_)
                );
                (c || cmd, b || !cmd)
            });
            let log = &shared.env.services.capability_log;
            if commands {
                log.record(&shared.id, "terminal.commands", "capture");
            }
            // One line per batch that carries output (plugins spec 26.5).
            if bytes {
                log.record(&shared.id, "terminal.capture", "");
            }
            if !inst.on_capture_events(&batch.events)? {
                ext.no_capture_export.store(true, Ordering::Release);
                lock(&ext.capture).clear();
            }
        }
        batch.lost
    } else {
        0
    };
    if capture_lost > 0 {
        let cmd =
            crate::events::bit(crate::bindings::plugin::crabitty::plugin::events::Kinds::COMMANDS);
        if ext.detailed_loss() {
            ext.push_loss(cmd, capture_lost, rr::LossReason::QueueFull);
        } else {
            lock(&shared.events).add_lost(capture_lost, cmd);
        }
    }
    // API 1.6: what the terminal knows about ssh panes, and marks that
    // failed.
    let more_1_6 = crate::calls_1_6::deliver(shared, inst)?;
    // Window events (API 1.2): one call each, as many as the rate allows
    // now; the rest waits for the next round.
    while let Some(event) = ext.windows.next_event(std::time::Instant::now()) {
        if !inst.on_window_event(event)? {
            ext.windows.no_export();
            break;
        }
    }
    Ok(!lock(&ext.bus).is_empty()
        || !lock(&ext.t2_events).is_empty()
        || !lock(&ext.capture).is_empty()
        || capture_lost > 0
        || more_1_6
        || ext.windows.waiting())
}
