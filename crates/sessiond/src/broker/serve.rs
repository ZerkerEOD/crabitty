//! The daemon's side of a brokered connection (supporter-services spec
//! 8.4, 5.2, 6.3; J2): each data socket the link opens is served as a TLS
//! server connection with `PeerKind::Broker`, then handed to the
//! listener's post-handshake path (`Listen::serve_accepted` with
//! `Origin::Broker`): the registry lookup, the unpaired path with its
//! limits, the per-device bound, and the connection layer, which puts the
//! connection's TLS exporter into `ConnInfo.exporter` and clears it when
//! the transport drops (`listen::ActorSink`).
//!
//! **Pre-authentication bounds** (6.3, ours to enforce on this path): the
//! daemon sees only the broker, so every brokered connection is one source.
//! At most `max_handshakes` handshakes run at once and they start at most
//! at the per-address rate (`per_addr_handshakes`, 10 a minute, burst 20);
//! a socket over either bound is closed at once without reading from it.
//! The handshake has the 10 s deadline and the ClientHello cap of
//! `TlsTransport::accept_with`. Failures and refusals are counted
//! ([`ServeCounters`]); nothing is logged per connection.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hermitty_broker_client::{RendezvousSink, duplex};
use hermitty_crypto::KeySigner;
use hermitty_session_proto::msg::DaemonCounters;
use hermitty_session_tls::{Accepted, ConnPolicy, Duplex, TlsError, TlsTransport};
use hermitty_session_transport::PeerKind;
use hermitty_ws::WsStream;

use crate::listen::{Listen, NetLimits, Origin, Rate};

/// One token bucket in thousandths of a token (6.3's rate).
#[derive(Debug)]
pub(crate) struct Bucket {
    milli: u64,
    at: Instant,
}

impl Bucket {
    /// A full bucket.
    pub(crate) fn full(r: Rate, now: Instant) -> Self {
        Self {
            milli: u64::from(r.burst) * 1000,
            at: now,
        }
    }

    /// Takes one token if there is one.
    pub(crate) fn take(&mut self, r: Rate, now: Instant) -> bool {
        let cap = u64::from(r.burst) * 1000;
        let ms =
            u64::try_from(now.saturating_duration_since(self.at).as_millis()).unwrap_or(u64::MAX);
        // `per_minute` tokens a minute: `per_minute` thousandths every 60 ms.
        let add = ms.saturating_mul(u64::from(r.per_minute)) / 60;
        if add > 0 {
            self.milli = self.milli.saturating_add(add).min(cap);
            // Only the time the tokens account for passes; the remainder
            // counts towards the next one.
            let used = add.saturating_mul(60) / u64::from(r.per_minute.max(1));
            self.at += Duration::from_millis(used.min(ms));
        }
        if self.milli >= 1000 {
            self.milli -= 1000;
            true
        } else {
            false
        }
    }
}

/// The counters of the brokered path (6.3; `DaemonInfo`, `doctor`).
#[derive(Debug, Default)]
pub struct ServeCounters {
    auth_failures: AtomicU64,
    rate_limited: AtomicU64,
    served: AtomicU64,
}

impl ServeCounters {
    /// As the listener reports its own: handshakes that failed and sockets
    /// refused by a bound (the unpaired path's counts are its listener's).
    #[must_use]
    pub fn snapshot(&self) -> DaemonCounters {
        DaemonCounters {
            auth_failures: self.auth_failures.load(Ordering::Relaxed),
            rate_limited: self.rate_limited.load(Ordering::Relaxed),
            unpaired_closed: 0,
        }
    }

    /// Handshakes that completed and were handed on.
    #[must_use]
    pub fn served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }
}

/// The bounds shared by every link generation of a service.
pub(crate) struct Gates {
    pub(crate) limits: NetLimits,
    running: AtomicUsize,
    bucket: Mutex<Bucket>,
    pub(crate) counters: ServeCounters,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl std::fmt::Debug for Gates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gates")
            .field("limits", &self.limits)
            .field("running", &self.running())
            .finish_non_exhaustive()
    }
}

impl Gates {
    pub(crate) fn new(limits: NetLimits, clock: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        let now = clock();
        Self {
            limits,
            running: AtomicUsize::new(0),
            bucket: Mutex::new(Bucket::full(limits.per_addr_handshakes, now)),
            counters: ServeCounters::default(),
            clock,
        }
    }

    /// A place among the running handshakes, if the rate and the bound
    /// allow one.
    fn enter(self: &Arc<Self>) -> Option<Place> {
        let max = self.limits.max_handshakes;
        let mut cur = self.running.load(Ordering::SeqCst);
        loop {
            if cur >= max {
                return None;
            }
            match self
                .running
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(c) => cur = c,
            }
        }
        let place = Place(Arc::clone(self));
        let now = (self.clock)();
        let rate_ok = self
            .bucket
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(self.limits.per_addr_handshakes, now);
        rate_ok.then_some(place)
    }

    /// Handshakes running now.
    pub(crate) fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }
}

/// A running handshake's place; released when dropped.
struct Place(Arc<Gates>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A TLS server handshake over a data socket (`PeerKind::Broker`).
pub(crate) type AcceptFn = Box<dyn Fn(Duplex, Instant) -> Result<Accepted, TlsError> + Send + Sync>;

/// The server handshake of `key` (5.1, 5.2): the TLS profile's server
/// configuration, `PeerKind::Broker`, the default rekey and lifetime.
pub(crate) fn accept_fn(key: Arc<dyn KeySigner>) -> Result<AcceptFn, String> {
    let cfg = hermitty_session_tls::server_config(key)
        .map_err(|e| format!("TLS server configuration: {e}"))?;
    Ok(Box::new(move |io, deadline| {
        TlsTransport::accept_with(
            io,
            Arc::clone(&cfg),
            PeerKind::Broker,
            deadline,
            ConnPolicy::default(),
        )
    }))
}

/// The data sockets of one link generation (one daemon key): the server
/// handshake of that key and the [`Listen`] whose post-handshake path
/// serves them.
pub(crate) struct DataSink {
    pub(crate) gates: Arc<Gates>,
    pub(crate) accept: AcceptFn,
    pub(crate) listen: Arc<Listen>,
}

impl std::fmt::Debug for DataSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataSink")
    }
}

impl DataSink {
    /// Serves one data socket on the calling thread (the link's
    /// short-lived thread): the bounds, the handshake, then the listener's
    /// path. The socket is closed on every refusal.
    pub(crate) fn serve(&self, ws: WsStream) {
        let Some(place) = self.gates.enter() else {
            self.gates
                .counters
                .rate_limited
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let deadline = Instant::now() + self.gates.limits.handshake_timeout;
        let Ok(io) = duplex(ws) else {
            drop(place);
            self.gates
                .counters
                .auth_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        // One of the generation listener's live connections from the
        // handshake on: its stop (the link's end, the daemon's stop) ends
        // the handshake and waits for it.
        let _live = self.listen.track(io.shutdown.clone());
        let accepted = (self.accept)(io, deadline);
        drop(place);
        match accepted {
            Ok(a) => {
                self.gates.counters.served.fetch_add(1, Ordering::Relaxed);
                self.listen.serve_accepted(a, Origin::Broker);
            }
            Err(_) => {
                self.gates
                    .counters
                    .auth_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The link's [`RendezvousSink`]: the current generation's [`DataSink`],
/// or nothing once the generation ended (the socket is then closed).
#[derive(Debug, Default)]
pub(crate) struct GenSink {
    pub(crate) current: Mutex<Option<Arc<DataSink>>>,
}

impl GenSink {
    pub(crate) fn set(&self, s: Option<Arc<DataSink>>) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = s;
    }
}

impl RendezvousSink for GenSink {
    fn data_socket(&self, ws: WsStream) {
        let sink = self
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(s) = sink {
            s.serve(ws);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_refills_at_the_rate_and_caps_at_the_burst() {
        let r = Rate {
            per_minute: 10,
            burst: 2,
        };
        let t0 = Instant::now();
        let mut b = Bucket::full(r, t0);
        assert!(b.take(r, t0));
        assert!(b.take(r, t0));
        assert!(!b.take(r, t0));
        // One token every 6 s, the remainder kept between calls.
        assert!(!b.take(r, t0 + Duration::from_secs(5)));
        assert!(b.take(r, t0 + Duration::from_secs(6)));
        assert!(!b.take(r, t0 + Duration::from_secs(7)));
        // Never more than the burst saved up.
        let later = t0 + Duration::from_secs(3600);
        assert!(b.take(r, later));
        assert!(b.take(r, later));
        assert!(!b.take(r, later));
    }
}
