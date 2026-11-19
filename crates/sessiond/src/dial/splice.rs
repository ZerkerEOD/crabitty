//! The splice of a dialled connection (supporter-services 6.5): the local
//! connection and the TLS plaintext, read **frame by frame** in both
//! directions. Each whole frame is forwarded as soon as it is read, so the
//! added latency is one frame; the lane-0 kinds that concern the device
//! key and its pins are the local daemon's, never the client's:
//!
//! - from the remote daemon, `DaemonRotation` (0x80) and `NotifyEpoch`
//!   (0x85), all their fragments, are consumed and never forwarded
//!   (6.5 items 2 to 4);
//! - towards the remote daemon, the local daemon injects
//!   `RotationAck` (and, with `EPOCH_ACK` granted, `NotifyEpochAck`) at a
//!   frame boundary of lane 0, and drops a client's own `RotationAck` and
//!   `NotifyEpochAck` (item 5);
//! - the inner `ClientHello` must offer `DEVICES` (item 1), and outer
//!   `Pong`s the client sent before it read `Dialed` are dropped (they
//!   answer the local connection's keepalive, not the remote daemon's);
//! - when the paired daemon has a hosted route and the broker ticket the
//!   local daemon keeps for it has less than [`RENEW_BELOW_MS`] left (or
//!   none is kept), the local daemon injects `TicketRenew` after the
//!   daemon's hello and consumes its answer (8.4): a `TicketIssued` is
//!   stored as `ticket-<daemon key id>` in the key store (and a new route
//!   recorded), the refusal of a daemon without a broker registration is
//!   dropped. Neither reaches the client.
//!
//! Any read or write failure, a frame that does not parse, a refused
//! rotation or epoch closes both connections.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crabitty_crypto::{KeyStore, PublicKey};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::{MAX_MAX_FRAME, MIN_MAX_FRAME, features};
use crabitty_session_tls::ExporterHandle;
use crabitty_session_transport::Transport;

use super::known::KnownStore;
use super::wire::{self, Frame, kinds};

/// Outer `Pong`s accepted before the inner hello.
const PONGS_MAX: usize = 16;

/// A device renews its broker ticket when less than this is left (8.4:
/// 6 hours); the one definition the phone's device agent uses too.
pub use crabitty_broker_client::RENEW_BELOW_MS;

/// The text of the refusal a daemon without a broker registration
/// answers `TicketRenew` with (`actor::phase6`'s `unsupported`).
const NO_REGISTRATION: &str = "this daemon has no broker registration";

/// Why a splice ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpliceEnd {
    /// One side closed or failed (the normal end).
    Closed,
    /// The inner `ClientHello` did not offer `DEVICES`, or the first
    /// message was not a hello.
    BadHello(&'static str),
    /// A frame did not parse.
    Protocol(&'static str),
    /// A `DaemonRotation` failed verification: "daemon key changed" (6.5
    /// item 3).
    RotationRefused,
    /// A `NotifyEpoch` not above the stored epoch (item 4).
    EpochRefused,
}

/// What the splice needs besides the two connections.
pub(crate) struct SpliceCtx {
    /// The key the TLS handshake proved.
    pub pinned: PublicKey,
    /// The connection's exporter (`notify v1`).
    pub exporter: ExporterHandle,
    /// The known-daemons file.
    pub known: Arc<KnownStore>,
    /// The key store (`K_notify`, the broker ticket).
    pub key_store: Option<Arc<dyn KeyStore>>,
    /// Renew the broker ticket inside this connection (8.4): the daemon's
    /// current key id (the ticket's key-store name) and its known route.
    pub renew: Option<Renew>,
}

/// A ticket renewal the splice carries out.
#[derive(Clone, Debug)]
pub(crate) struct Renew {
    /// The daemon's current key id.
    pub daemon: crabitty_crypto::KeyId,
    /// The known route's routing id.
    pub routing_id: [u8; 16],
    /// The keys a renewed ticket may be signed by: the pinned key and,
    /// during a rotation, the announced next key.
    pub keys: Vec<PublicKey>,
    /// The stored ticket's expiry, if one parses (a renewed ticket must
    /// run later).
    pub stored_exp_ms: Option<u64>,
    /// The wall clock when the dial started (Unix ms).
    pub now_ms: u64,
}

/// Whether the ticket `stored` (the key store's bytes, if any) is due for
/// renewal at `now_ms` (8.4): missing, unreadable, or less than
/// [`RENEW_BELOW_MS`] left.
#[must_use]
pub fn renewal_due(stored: Option<&[u8]>, now_ms: u64) -> bool {
    let t = stored.and_then(|b| crabitty_broker_client::Ticket::from_bytes(b).ok());
    crabitty_broker_client::renewal_due_within(t.as_ref(), now_ms, RENEW_BELOW_MS)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The client-to-daemon writer, shared by the forwarding thread and the
/// injector so that an injected message lands on a frame boundary of
/// lane 0.
struct Up {
    w: Box<dyn Write + Send>,
    /// A forwarded lane-0 message is in the middle of its fragments.
    ctl_open: bool,
    /// Injected frames waiting for that message's last fragment.
    pending: Vec<Vec<u8>>,
}

impl Up {
    fn forward(&mut self, f: &Frame) -> std::io::Result<()> {
        self.w.write_all(&f.bytes)?;
        if f.control() {
            self.ctl_open = f.more();
            if !self.ctl_open {
                for p in std::mem::take(&mut self.pending) {
                    self.w.write_all(&p)?;
                }
            }
        }
        self.w.flush()
    }

    fn inject(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        if self.ctl_open {
            self.pending.push(bytes);
            return Ok(());
        }
        self.w.write_all(&bytes)?;
        self.w.flush()
    }
}

/// The negotiated values the downstream thread learns from `ServerHello`.
#[derive(Clone, Copy)]
struct Hello {
    features: u64,
    max_frame: u32,
}

/// Runs the splice until either side ends; both are shut down before it
/// returns. Blocks: run it on the dial's own thread.
pub(crate) fn run(
    local: Box<dyn Transport>,
    mut remote: Box<dyn Transport>,
    ctx: &SpliceCtx,
) -> SpliceEnd {
    let local_sd = local.shutdown_handle();
    let remote_sd = remote.shutdown_handle();
    let stop = {
        let (a, b) = (local_sd.clone(), remote_sd.clone());
        move || {
            a.shutdown();
            b.shutdown();
        }
    };
    let (Ok(local_w), Ok(remote_w)) = (local.split_writer(), remote.split_writer()) else {
        stop();
        return SpliceEnd::Closed;
    };
    let up = Arc::new(Mutex::new(Up {
        w: remote_w,
        ctl_open: false,
        pending: Vec::new(),
    }));
    let upstream = {
        let up = Arc::clone(&up);
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("dial-up".into())
            .spawn(move || {
                let mut local = local;
                let end = upstream(&mut *local, &up);
                stop();
                end
            })
    };
    let upstream = match upstream {
        Ok(j) => j,
        Err(_) => {
            stop();
            return SpliceEnd::Closed;
        }
    };
    let down = downstream(&mut *remote, local_w, &up, ctx);
    stop();
    let up_end = upstream.join().unwrap_or(SpliceEnd::Closed);
    // The more telling of the two ends.
    match (down, up_end) {
        (SpliceEnd::Closed, e) => e,
        (e, _) => e,
    }
}

/// Client → remote daemon.
fn upstream(local: &mut dyn Read, up: &Mutex<Up>) -> SpliceEnd {
    let k = kinds();
    // The inner hello, after any outer `Pong`s.
    let mut pongs = 0;
    loop {
        let f = match wire::read_frame(local, MAX_MAX_FRAME) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => return SpliceEnd::Closed,
        };
        if f.control() && !f.more() && f.head.kind == k.pong && pongs < PONGS_MAX {
            pongs += 1;
            continue;
        }
        if !(f.control() && !f.more() && f.head.kind == k.client_hello) {
            return SpliceEnd::BadHello("the first message inside the splice is not a hello");
        }
        match wire::decode(&f.bytes, 0, MAX_MAX_FRAME) {
            Some(ControlMsg::ClientHello { features: f2, .. }) if f2 & features::DEVICES != 0 => {}
            Some(ControlMsg::ClientHello { .. }) => {
                return SpliceEnd::BadHello("the inner hello does not offer DEVICES");
            }
            _ => return SpliceEnd::BadHello("the inner hello does not decode"),
        }
        if lock(up).forward(&f).is_err() {
            return SpliceEnd::Closed;
        }
        break;
    }
    // Every later frame; a client's own `RotationAck` or `NotifyEpochAck`
    // is dropped whole.
    let mut dropping = false;
    loop {
        let f = match wire::read_frame(local, MAX_MAX_FRAME) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => return SpliceEnd::Closed,
        };
        if f.control() {
            let open = lock(up).ctl_open;
            if dropping {
                dropping = f.more();
                continue;
            }
            if !open && (f.head.kind == k.rotation_ack || f.head.kind == k.notify_epoch_ack) {
                dropping = f.more();
                continue;
            }
        }
        if lock(up).forward(&f).is_err() {
            return SpliceEnd::Closed;
        }
    }
}

/// Remote daemon → client, with the notices consumed.
fn downstream(
    remote: &mut dyn Read,
    mut local_w: Box<dyn Write + Send>,
    up: &Mutex<Up>,
    ctx: &SpliceCtx,
) -> SpliceEnd {
    let k = kinds();
    let mut fwd =
        |f: &Frame| -> bool { local_w.write_all(&f.bytes).is_ok() && local_w.flush().is_ok() };
    // The inner `ServerHello` (or `Refused`) comes first.
    let first = match wire::read_frame(remote, MAX_MAX_FRAME) {
        Ok(Some(f)) => f,
        Ok(None) | Err(_) => return SpliceEnd::Closed,
    };
    if !(first.control() && !first.more()) {
        return SpliceEnd::Protocol("the daemon's first message is not a hello");
    }
    let hello = if first.head.kind == k.server_hello {
        match wire::decode(&first.bytes, 0, MAX_MAX_FRAME) {
            Some(ControlMsg::ServerHello {
                features,
                max_frame,
                ..
            }) => Hello {
                features,
                max_frame,
            },
            _ => return SpliceEnd::Protocol("the daemon's hello does not decode"),
        }
    } else if first.head.kind == k.refused {
        let _ = fwd(&first);
        return SpliceEnd::Closed;
    } else {
        return SpliceEnd::Protocol("the daemon's first message is not a hello");
    };
    if !fwd(&first) {
        return SpliceEnd::Closed;
    }
    let cap = hello.max_frame.clamp(MIN_MAX_FRAME, MAX_MAX_FRAME);
    // 8.4: a fresh ticket inside the end-to-end channel.
    let mut renewing = false;
    if ctx.renew.is_some()
        && hello.features & features::DEVICES != 0
        && let Ok(b) = wire::encode(ControlMsg::TicketRenew, hello.max_frame)
    {
        if lock(up).inject(b).is_err() {
            return SpliceEnd::Closed;
        }
        renewing = true;
    }
    // Lane-0 state: a forwarded message is open, or a consumed one
    // collects its fragments here.
    let mut fwd_open = false;
    let mut consuming: Option<Vec<u8>> = None;
    loop {
        let f = match wire::read_frame(remote, cap) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => return SpliceEnd::Closed,
        };
        if f.control() {
            if let Some(buf) = consuming.as_mut() {
                // The control cap bounds a consumed message (64 KiB plus
                // headers; the decoder checks the body again).
                if buf.len() + f.bytes.len() > (64 << 10) + 64 * 8 {
                    return SpliceEnd::Protocol("a notice over its cap");
                }
                buf.extend_from_slice(&f.bytes);
                if !f.more() {
                    let all = consuming.take().unwrap_or_default();
                    if let Err(e) = consume(&all, hello, up, ctx) {
                        return e;
                    }
                }
                continue;
            }
            if renewing
                && !fwd_open
                && !f.more()
                && (f.head.kind == k.ticket_issued || f.head.kind == k.error)
            {
                match wire::decode(&f.bytes, hello.features, hello.max_frame) {
                    Some(ControlMsg::TicketIssued { ticket, broker_url }) => {
                        renewing = false;
                        store_ticket(&ticket, &broker_url, ctx);
                        continue;
                    }
                    Some(ControlMsg::Error { message, .. }) if message == NO_REGISTRATION => {
                        renewing = false;
                        continue;
                    }
                    _ => {}
                }
            }
            if !fwd_open && (f.head.kind == k.daemon_rotation || f.head.kind == k.notify_epoch) {
                if f.more() {
                    consuming = Some(f.bytes);
                } else if let Err(e) = consume(&f.bytes, hello, up, ctx) {
                    return e;
                }
                continue;
            }
            fwd_open = f.more();
        }
        if !fwd(&f) {
            return SpliceEnd::Closed;
        }
    }
}

/// Handles one consumed notice (6.5 items 3 and 4).
fn consume(frames: &[u8], hello: Hello, up: &Mutex<Up>, ctx: &SpliceCtx) -> Result<(), SpliceEnd> {
    match wire::decode(frames, hello.features, hello.max_frame) {
        Some(ControlMsg::DaemonRotation {
            next_public,
            sig_old,
            sig_next,
        }) => {
            let next =
                PublicKey::from_sec1(&next_public).map_err(|_| SpliceEnd::RotationRefused)?;
            if !crabitty_pairing::daemon_rotation_verify(&ctx.pinned, &next, &sig_old, &sig_next) {
                return Err(SpliceEnd::RotationRefused);
            }
            // Stored before it is acknowledged: the daemon may switch as
            // soon as every device answered.
            if ctx.known.store_next(&ctx.pinned, &next).is_err() {
                return Err(SpliceEnd::Closed);
            }
            let ack = wire::encode(
                ControlMsg::RotationAck {
                    next_key_id: next.key_id().0,
                },
                hello.max_frame,
            )
            .map_err(|_| SpliceEnd::Closed)?;
            lock(up).inject(ack).map_err(|_| SpliceEnd::Closed)
        }
        Some(ControlMsg::NotifyEpoch { epoch }) => {
            // Supporter-services 10.2 as amended in Phase 7: on a
            // connection granted `EPOCH_ACK` the local daemon acknowledges
            // (the remote daemon repeats the announcement until it does).
            let acks = hello.features & features::EPOCH_ACK != 0;
            if !notify_epoch(epoch, acks, ctx)? || !acks {
                return Ok(());
            }
            let ack = wire::encode(ControlMsg::NotifyEpochAck { epoch }, hello.max_frame)
                .map_err(|_| SpliceEnd::Closed)?;
            lock(up).inject(ack).map_err(|_| SpliceEnd::Closed)
        }
        _ => Err(SpliceEnd::Protocol("a notice does not decode")),
    }
}

/// A renewed ticket (8.4): kept in the key store where the paired ticket
/// is, `ticket-<daemon key id>`; a ticket for another routing id (the
/// daemon took a new route, `devices rotate-route`) also records that
/// route in the known-daemons file. A ticket that does not parse or fails
/// the bounds the phone's device agent applies too (multi-use, signed by
/// the daemon, expiry ahead, at most 24 h + 60 s ahead and later than the
/// stored one; `crabitty_broker_client::renewed_ticket_ok`) is dropped;
/// the splice goes on either way.
fn store_ticket(bytes: &[u8], broker_url: &str, ctx: &SpliceCtx) {
    let (Some(r), Some(store)) = (&ctx.renew, &ctx.key_store) else {
        return;
    };
    let Ok(t) = crabitty_broker_client::Ticket::from_bytes(bytes) else {
        return;
    };
    let keys: Vec<&PublicKey> = r.keys.iter().collect();
    if !crabitty_broker_client::renewed_ticket_ok(&t, &keys, r.now_ms, r.stored_exp_ms) {
        return;
    }
    if t.routing_id != r.routing_id
        && ctx
            .known
            .set_broker(&r.daemon, broker_url, t.routing_id)
            .is_err()
    {
        return;
    }
    let _ = store.put(
        &crate::relay::watch_key_service(),
        &super::ticket_name(&r.daemon),
        bytes,
    );
}

/// `NotifyEpoch` (10.2, 6.5 item 4): only forward; `K_notify(epoch)` from
/// this connection's own exporter goes to the key store, the previous
/// epoch's key is kept, the epoch is recorded. With `acks` (`EPOCH_ACK`
/// granted; 10.2 as amended in Phase 7) the stored epoch announced again
/// replaces its key with this connection's (the daemon did the same);
/// without it, as before, it closes. `Ok(true)`: the key is stored.
fn notify_epoch(epoch: u32, acks: bool, ctx: &SpliceCtx) -> Result<bool, SpliceEnd> {
    let stored = match ctx.known.epoch(&ctx.pinned) {
        Ok(Some(e)) => e,
        // A daemon this device has no entry for: nothing to record.
        Ok(None) => return Ok(false),
        Err(_) => return Err(SpliceEnd::Closed),
    };
    let again = acks && epoch == stored;
    if epoch <= stored && !again {
        return Err(SpliceEnd::EpochRefused);
    }
    let Some(store) = &ctx.key_store else {
        return Err(SpliceEnd::Closed);
    };
    let k = ctx
        .exporter
        .exporter("notify v1", Some(&epoch.to_be_bytes()))
        .map_err(|_| SpliceEnd::Closed)?;
    let k = crabitty_crypto::zeroize::Zeroizing::new(k);
    let service = crate::relay::watch_key_service();
    let id = ctx.pinned.key_id();
    store
        .put(&service, &super::notify_name(&id, epoch), &*k)
        .map_err(|_| SpliceEnd::Closed)?;
    if again {
        return Ok(true);
    }
    match ctx.known.set_epoch(&ctx.pinned, epoch) {
        Ok(true) => {}
        _ => return Err(SpliceEnd::Closed),
    }
    // Keep the new and the previous epoch's keys (10.2); older ones go.
    for old in stored.saturating_sub(1)..epoch.saturating_sub(1) {
        if old > 0 {
            let _ = store.delete(&service, &super::notify_name(&id, old));
        }
    }
    Ok(true)
}
