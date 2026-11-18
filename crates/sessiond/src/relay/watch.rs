//! Watcher threads (spec 3.3, 15.4): one per watched relay origin. Each
//! long-polls that relay's inbox for this daemon's device key, opens the
//! notices of the watches it holds, raises `host.unreachable` and
//! `host.recovered` on the bus (a new event id per firing; duplicates by
//! `(handle, fired_at)` dropped by the relay client), acknowledges them,
//! and reports a relay it has not reached for 10 minutes as a local
//! diagnostic (log, and the actor's banner on next attach), not a host
//! event.
//!
//! A hostile relay can delay, suppress or replay a sealed notice (the
//! accepted residual, threat model B5/B6); it cannot make this thread spin
//! (polls are spaced by the relay client), grow its memory (pages and
//! deduplication sets are capped, the command queue is bounded) or hold
//! anything but this thread (each poll is one helper with a deadline).

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Duration;

use hermitty_notify::{Event, EventKind, HostRef, Origin};
use hermitty_relay_client::encoding::hex_decode;
use hermitty_relay_client::{Exchange, HeldWatch, RelayUrl, Watcher, WatcherEvent};
use hermitty_session_proto::msg::WatchInfo;

use super::{Core, KEY_RETRY_MS, QUEUE, lock, log};
use crate::msg::RelayMsg;

/// What a watcher thread is asked to do.
pub(crate) enum Cmd {
    Hold(HeldWatch),
    Release([u8; 16]),
    Wake,
    Stop,
}

/// A running watcher thread.
pub(crate) struct Handle {
    pub tx: SyncSender<Cmd>,
    join: std::thread::JoinHandle<()>,
}

impl Handle {
    pub fn finished(&self) -> bool {
        self.join.is_finished()
    }

    pub fn join_if_finished(self) {
        if self.join.is_finished() {
            let _ = self.join.join();
        }
    }
}

pub(crate) fn spawn(core: Arc<Core>, relay: RelayUrl) -> Result<Handle, String> {
    let (tx, rx) = sync_channel(QUEUE);
    let join = std::thread::Builder::new()
        .name("sessiond-relay-watch".into())
        .spawn(move || run(&core, relay, &rx))
        .map_err(|e| format!("no thread for a relay watcher: {e}"))?;
    Ok(Handle { tx, join })
}

/// The status snapshot's `watching` list from the state file, keeping the
/// live fields the threads set.
pub(crate) fn refresh_status(core: &Core) {
    let held = core.state.get().held;
    let mut status = lock(&core.status);
    let old = std::mem::take(&mut status.watching);
    status.watching = held
        .into_iter()
        .filter_map(|h| {
            let handle = hex_decode::<16>(&h.handle)?;
            let live = old.iter().find(|w| w.handle == handle);
            Some(WatchInfo {
                handle,
                host_id: h.host_id,
                host_label: h.host_label,
                relay_origin: h.relay,
                unreachable: live.is_some_and(|w| w.unreachable),
                last_poll_ms: live.and_then(|w| w.last_poll_ms),
                relay_down_since_ms: live.and_then(|w| w.relay_down_since_ms),
            })
        })
        .collect();
}

fn update_live(core: &Core, w: &Watcher) {
    let views = w.watches();
    let last = w.last_ok_ms();
    let down = w.relay_down().then(|| last.unwrap_or(0));
    let mut status = lock(&core.status);
    for info in &mut status.watching {
        if info.relay_origin != w.relay().origin() {
            continue;
        }
        if let Some(v) = views.iter().find(|v| v.handle == info.handle) {
            info.unreachable = v.unreachable;
        }
        info.last_poll_ms = last;
        info.relay_down_since_ms = down;
    }
}

/// The held watches of this origin from the state file, with their keys.
/// `Err`: the key store could not give them now (retry later).
fn load_held(core: &Core, origin: &str) -> Result<Vec<HeldWatch>, String> {
    let mut out = Vec::new();
    for h in core.state.get().held {
        if h.relay != origin {
            continue;
        }
        let Some(handle) = hex_decode::<16>(&h.handle) else {
            continue;
        };
        let key = core.get_key(&format!("held-{}", h.handle))?;
        out.push(HeldWatch {
            handle,
            key,
            host_id: h.host_id,
            host_label: h.host_label,
            deadline_s: h.deadline_s,
        });
    }
    Ok(out)
}

fn host_of(h: &hermitty_relay_client::NoticeHost) -> HostRef {
    HostRef {
        id: h.id.clone(),
        label: h.label.clone(),
        tags: h.tags.clone(),
    }
}

/// Raises a watcher's events (spec 12.2).
fn raise(core: &Core, events: Vec<WatcherEvent>, origin: &str) {
    let now = core.opts.clock.wall_ms();
    for e in events {
        match e {
            WatcherEvent::Unreachable {
                handle,
                host,
                fired_at,
                deadline_s,
            } => {
                let mut ev = Event::new(
                    EventKind::HostUnreachable,
                    Origin::Relay,
                    host_of(&host),
                    now,
                );
                ev.data.insert("fired_at".into(), fired_at.into());
                ev.data
                    .insert("deadline_s".into(), u64::from(deadline_s).into());
                core.raise(ev);
                core.to_actor(RelayMsg::Watch {
                    handle,
                    unreachable: true,
                });
            }
            WatcherEvent::Recovered {
                handle,
                host,
                fired_at,
                down_ms,
            } => {
                let mut ev =
                    Event::new(EventKind::HostRecovered, Origin::Relay, host_of(&host), now);
                ev.data.insert("fired_at".into(), fired_at.into());
                if let Some(d) = down_ms {
                    ev.data.insert("down_ms".into(), d.into());
                }
                core.raise(ev);
                core.to_actor(RelayMsg::Watch {
                    handle,
                    unreachable: false,
                });
            }
            WatcherEvent::RelayDown { error, .. } => {
                let m =
                    format!("the relay {origin} has not been reachable for 10 minutes ({error})");
                log(&m);
                core.to_actor(RelayMsg::Diagnostic(m));
            }
            WatcherEvent::RelayRestored { down_ms } => {
                log(&format!(
                    "the relay {origin} answers again after {} s",
                    down_ms / 1000
                ));
            }
        }
    }
}

/// The diagnostic of spec 9.8 for a watch whose hosted monitoring ends
/// (the relay's `service_ends`, read through `Watcher::service_ends`; J2):
/// "hosted monitoring of <host> ends on <UTC date>", so a silent stop is
/// never mistaken for "host is fine". Raised once per watch and end time.
pub(crate) fn service_end_text(label: &str, ends_ms: u64) -> String {
    let when = hermitty_notify::format_rfc3339(ends_ms);
    let day = when.get(..10).unwrap_or(&when);
    format!(
        "hosted monitoring of {} ends on {day} (UTC): its daemon's relay service is ending; after \
         that this host's alerts stop",
        hermitty_session_proto::text::sanitize(label, 64)
    )
}

/// Raises the 9.8 diagnostic for every watch whose end is new.
fn raise_service_ends(
    core: &Core,
    w: &Watcher,
    seen: &mut std::collections::HashMap<[u8; 16], u64>,
) {
    let ends = w.service_ends();
    seen.retain(|h, _| ends.iter().any(|(e, _)| e == h));
    for (handle, ends_ms) in ends {
        if seen.get(&handle) == Some(&ends_ms) {
            continue;
        }
        seen.insert(handle, ends_ms);
        let hex: String = handle.iter().map(|b| format!("{b:02x}")).collect();
        let label = core
            .state
            .get()
            .held
            .into_iter()
            .find(|h| h.handle == hex)
            .map_or_else(|| hex.clone(), |h| h.host_label);
        let m = service_end_text(&label, ends_ms);
        log(&m);
        core.to_actor(RelayMsg::Diagnostic(m));
    }
}

/// Logs the first failed exchange of a run of failures (the relay-down
/// diagnostic comes only after 10 minutes; this says why at once).
struct Noted {
    inner: Arc<dyn Exchange>,
    origin: String,
    failing: std::sync::atomic::AtomicBool,
}

impl Exchange for Noted {
    fn exchange(
        &self,
        r: hermitty_relay_client::HttpRequest,
    ) -> Result<hermitty_relay_client::HttpResponse, hermitty_relay_client::ExchangeError> {
        use std::sync::atomic::Ordering;
        let out = self.inner.exchange(r);
        match &out {
            Ok(_) => self.failing.store(false, Ordering::Relaxed),
            Err(e) => {
                if !self.failing.swap(true, Ordering::Relaxed) {
                    log(&format!("polling {} failed: {e}", self.origin));
                }
            }
        }
        out
    }
}

fn run(core: &Arc<Core>, relay: RelayUrl, rx: &Receiver<Cmd>) {
    let origin = relay.origin().to_string();
    let poll_timeout = Duration::from_secs(core.opts.poll_wait_s + 10);
    let ex: Arc<dyn Exchange> = Arc::new(Noted {
        inner: core.pinned(&relay, poll_timeout),
        origin: origin.clone(),
        failing: std::sync::atomic::AtomicBool::new(false),
    });
    let mut watcher: Option<Watcher> = None;
    let mut ends_seen = std::collections::HashMap::new();
    // Commands that arrived before the identity and the stored keys loaded.
    let mut pending: Vec<Cmd> = Vec::new();
    let mut retry_at = core.opts.clock.mono_ms();
    let max = u64::try_from(core.opts.max_wait.as_millis()).unwrap_or(u64::MAX);
    loop {
        let now = core.opts.clock.mono_ms();
        let due = match &watcher {
            Some(w) if !w.watches().is_empty() => w.next_due_ms(),
            Some(_) => u64::MAX,
            None => retry_at,
        };
        match rx.recv_timeout(Duration::from_millis(due.saturating_sub(now).min(max))) {
            Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(Cmd::Wake) | Err(RecvTimeoutError::Timeout) => {}
            Ok(cmd) => pending.push(cmd),
        }
        if watcher.is_none() && core.opts.clock.mono_ms() >= retry_at {
            match core.ids.get(false).and_then(|id| {
                let held = load_held(core, &origin)?;
                Ok((id, held))
            }) {
                Ok((id, held)) => {
                    let mut w = Watcher::new(
                        relay.clone(),
                        id,
                        Arc::clone(&core.seqs),
                        Arc::clone(&core.opts.clock),
                    );
                    w.set_wait(core.opts.poll_wait_s);
                    for h in held {
                        w.hold(h);
                    }
                    watcher = Some(w);
                }
                Err(e) => {
                    log(&format!("the watcher of {origin} waits: {e}"));
                    retry_at = core.opts.clock.mono_ms() + KEY_RETRY_MS;
                }
            }
        }
        let Some(w) = watcher.as_mut() else {
            // Keep the commands (bounded by the queue's size times the
            // retries; a stuck key store is reported above).
            pending.truncate(QUEUE * 4);
            continue;
        };
        for cmd in pending.drain(..) {
            match cmd {
                Cmd::Hold(h) => w.hold(h),
                Cmd::Release(handle) => {
                    w.release(&handle);
                }
                Cmd::Wake | Cmd::Stop => {}
            }
        }
        if w.watches().is_empty() {
            if core.state.get().held.iter().all(|h| h.relay != origin) {
                // Nothing left to watch at this relay.
                log(&format!("no watch left at {origin}"));
                return;
            }
            continue;
        }
        if core.opts.clock.mono_ms() >= w.next_due_ms() {
            let events = w.step(&*ex);
            update_live(core, w);
            if !events.is_empty() {
                raise(core, events, &origin);
            }
            raise_service_ends(core, w, &mut ends_seen);
        }
    }
}

#[cfg(test)]
mod service_end_tests {
    /// Spec 9.8 (J2): the diagnostic names the host and the UTC day, and a
    /// hostile label is sanitised.
    #[test]
    fn the_service_end_diagnostic_names_the_host_and_the_day() {
        // 2025-11-18T00:00:00Z
        let t = super::service_end_text("build\u{1b}[31m-box", 1_763_424_000_000);
        assert!(t.contains("ends on 2025-11-18 (UTC)"), "{t}");
        assert!(t.starts_with("hosted monitoring of build"), "{t}");
        assert!(!t.contains('\u{1b}'), "{t}");
    }
}
