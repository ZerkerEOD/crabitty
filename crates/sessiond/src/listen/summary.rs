//! Failure counters and their summary (supporter-services spec 6.3):
//! failed authentications, rate-limit hits and closed unpaired
//! connections are counted (for `DaemonInfo` and `doctor`) and written to
//! the access log and the daemon log as **one** summary per interval when
//! non-zero. Never one record per event: a network attacker drives the
//! events, and per-event records would let it fill the log.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_session_proto::msg::DaemonCounters;
use crabitty_session_transport::PeerKind;

use crate::conn::LogSink;
use crate::msg::{AccessAction, AccessRecord};

/// Where summary records go (the access log, `Persist::access`).
pub type AccessSink = Arc<dyn Fn(AccessRecord) + Send + Sync>;

/// One interval's failure summary as numbers (supporter-services 15: the
/// daemon raises `device.auth_failed` from it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FailureSummary {
    /// Failed handshakes and refused proofs.
    pub auth_failures: u64,
    /// Connections closed by a pre-authentication bound.
    pub rate_limited: u64,
    /// Unpaired connections closed without pairing.
    pub unpaired_closed: u64,
    /// The interval the counts cover.
    pub span: Duration,
    /// The configured summary interval (6.3: 10 minutes).
    pub window: Duration,
}

/// Where summaries go as events (`device.auth_failed`); called on the
/// summary thread, at most once per interval.
pub type AlertSink = Arc<dyn Fn(FailureSummary) + Send + Sync>;

/// What a counter counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A handshake that failed or timed out, a refused proof.
    AuthFailure,
    /// A connection closed by a pre-authentication bound.
    RateLimited,
    /// An unpaired connection closed without pairing.
    UnpairedClosed,
}

#[derive(Default)]
struct State {
    pending: [u64; 3],
    stopped: bool,
}

struct Shared {
    totals: [AtomicU64; 3],
    state: Mutex<State>,
    cv: Condvar,
    every: Duration,
    access: Option<AccessSink>,
    alert: Option<AlertSink>,
    log: LogSink,
}

/// The counters and the summary thread; cloning shares them.
#[derive(Clone)]
pub(crate) struct Summary(Arc<Shared>);

impl std::fmt::Debug for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Summary")
            .field("counters", &self.counters())
            .finish()
    }
}

const fn index(e: Event) -> usize {
    match e {
        Event::AuthFailure => 0,
        Event::RateLimited => 1,
        Event::UnpairedClosed => 2,
    }
}

impl Summary {
    /// Starts the summary thread (it sleeps until something is counted).
    pub(crate) fn start(
        every: Duration,
        access: Option<AccessSink>,
        alert: Option<AlertSink>,
        log: LogSink,
    ) -> std::io::Result<Self> {
        let s = Self(Arc::new(Shared {
            totals: Default::default(),
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            every,
            access,
            alert,
            log,
        }));
        let shared = Arc::clone(&s.0);
        std::thread::Builder::new()
            .name("listen-summary".into())
            .spawn(move || run(&shared))?;
        Ok(s)
    }

    /// Counts one event.
    pub(crate) fn note(&self, e: Event) {
        let i = index(e);
        self.0.totals[i].fetch_add(1, Ordering::Relaxed);
        let mut s = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        let first = s.pending.iter().all(|n| *n == 0);
        s.pending[i] = s.pending[i].saturating_add(1);
        drop(s);
        if first {
            self.0.cv.notify_all();
        }
    }

    /// The totals since the service started.
    pub(crate) fn counters(&self) -> DaemonCounters {
        let t = &self.0.totals;
        DaemonCounters {
            auth_failures: t[0].load(Ordering::Relaxed),
            rate_limited: t[1].load(Ordering::Relaxed),
            unpaired_closed: t[2].load(Ordering::Relaxed),
        }
    }

    /// Writes what is pending (one last summary) and ends the thread.
    pub(crate) fn stop(&self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stopped = true;
        self.0.cv.notify_all();
    }
}

fn run(t: &Shared) {
    let mut last = Instant::now();
    let mut s = t.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let idle = s.pending.iter().all(|n| *n == 0);
        if s.stopped {
            if !idle {
                let p = std::mem::take(&mut s.pending);
                drop(s);
                emit(t, p, last.elapsed());
            }
            return;
        }
        if idle {
            s = t.cv.wait(s).unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        let due = last + t.every;
        let now = Instant::now();
        if now >= due {
            let p = std::mem::take(&mut s.pending);
            let span = now.duration_since(last);
            last = now;
            drop(s);
            emit(t, p, span);
            s = t.state.lock().unwrap_or_else(PoisonError::into_inner);
        } else {
            s =
                t.cv.wait_timeout(s, due - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
        }
    }
}

/// The summary's text (no address, no key, no content).
pub(crate) fn summary_text(p: [u64; 3], span: Duration) -> String {
    format!(
        "network listener: {} failed authentications, {} rate-limited, {} unpaired closed in the last {} s",
        p[0],
        p[1],
        p[2],
        span.as_secs()
    )
}

fn emit(t: &Shared, p: [u64; 3], span: Duration) {
    let text = summary_text(p, span);
    (t.log)(&text);
    if let Some(a) = &t.access {
        a(AccessRecord {
            time_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            action: AccessAction::AuthFailureSummary,
            session: None,
            client_kind: None,
            role: None,
            transport: PeerKind::Tls,
            pid: None,
            uid: None,
            bridge_addr: None,
            detail: Some(text),
            control: None,
        });
    }
    if let Some(a) = &t.alert {
        a(FailureSummary {
            auth_failures: p[0],
            rate_limited: p[1],
            unpaired_closed: p[2],
            span,
            window: t.every,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_events_make_one_summary_per_interval_and_none_when_quiet() {
        let records = Arc::new(Mutex::new(Vec::<AccessRecord>::new()));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let alerts = Arc::new(Mutex::new(Vec::<FailureSummary>::new()));
        let (r, l, al) = (
            Arc::clone(&records),
            Arc::clone(&lines),
            Arc::clone(&alerts),
        );
        let s = Summary::start(
            Duration::from_millis(300),
            Some(Arc::new(move |a| r.lock().unwrap().push(a))),
            Some(Arc::new(move |f| al.lock().unwrap().push(f))),
            Arc::new(move |line: &str| l.lock().unwrap().push(line.to_owned())),
        )
        .unwrap();
        for _ in 0..500 {
            s.note(Event::RateLimited);
        }
        for _ in 0..7 {
            s.note(Event::AuthFailure);
        }
        s.note(Event::UnpairedClosed);
        assert_eq!(
            s.counters(),
            DaemonCounters {
                auth_failures: 7,
                rate_limited: 500,
                unpaired_closed: 1
            }
        );
        let end = Instant::now() + Duration::from_secs(5);
        while records.lock().unwrap().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Quiet afterwards: nothing more is written.
        std::thread::sleep(Duration::from_millis(700));
        let recs = records.lock().unwrap().clone();
        assert_eq!(recs.len(), 1, "{recs:?}");
        let d = recs[0].detail.clone().unwrap();
        assert!(d.contains("7 failed authentications"), "{d}");
        assert!(d.contains("500 rate-limited"), "{d}");
        assert!(d.contains("1 unpaired closed"), "{d}");
        assert_eq!(recs[0].action, AccessAction::AuthFailureSummary);
        assert_eq!(recs[0].transport, PeerKind::Tls);
        assert_eq!(recs[0].bridge_addr, None);
        assert_eq!(lines.lock().unwrap().len(), 1);
        // One alert per summary, with the same numbers (`device.auth_failed`).
        let al = alerts.lock().unwrap().clone();
        assert_eq!(al.len(), 1, "{al:?}");
        assert_eq!(
            (
                al[0].auth_failures,
                al[0].rate_limited,
                al[0].unpaired_closed
            ),
            (7, 500, 1)
        );
        // The next burst waits for the next interval; stop writes it.
        s.note(Event::AuthFailure);
        s.stop();
        let end = Instant::now() + Duration::from_secs(5);
        while records.lock().unwrap().len() < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        let recs = records.lock().unwrap().clone();
        assert_eq!(recs.len(), 2);
        assert!(recs[1].detail.as_deref().unwrap().contains("1 failed"));
    }
}
