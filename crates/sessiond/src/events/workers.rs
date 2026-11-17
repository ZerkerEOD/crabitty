//! Outbox delivery workers (spec 14.3): four threads take due deliveries
//! from the journal, deliver each through the channel router (every sink
//! keeps the 10 s budget: the desktop helper is killed after it, plugin
//! calls carry the plugin host's deadline), and record the outcome, which
//! settles the delivery or schedules its retry (5 s doubling, at most 1 h,
//! for up to 24 h). The outbox is never locked while a sink runs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use hermitty_notify::{ChannelSink, Delivery, DeliveryError, Outbox, Settlement};

use super::log::EventLog;

/// Workers (14.3).
pub const WORKERS: usize = 4;
/// Longest a worker sleeps before looking again.
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// The outbox shared by the bus thread (which enqueues) and the workers.
#[derive(Debug)]
pub struct Work {
    /// The journal.
    pub outbox: Mutex<Outbox>,
    /// Signalled on enqueue and stop.
    pub cv: Condvar,
    /// Stop.
    pub stop: AtomicBool,
}

impl Work {
    /// Wraps an opened journal.
    #[must_use]
    pub fn new(outbox: Outbox) -> Arc<Self> {
        Arc::new(Self {
            outbox: Mutex::new(outbox),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        })
    }

    /// Locks the journal.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Outbox> {
        self.outbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wakes the workers (new deliveries, a settled attempt, the stop).
    /// Takes the journal's lock first, so a worker between its check and
    /// its wait cannot miss it (the workers wait without a timeout when
    /// nothing is journalled). Never call it with the lock held.
    pub fn wake(&self) {
        drop(self.lock());
        self.cv.notify_all();
    }
}

/// Records one attempt's outcome in the journal and the event log.
pub fn settle(
    work: &Work,
    log: &Mutex<EventLog>,
    seq: u64,
    d: &Delivery,
    r: &Result<(), DeliveryError>,
    now: SystemTime,
) -> Settlement {
    let s = work.lock().complete(seq, r, now);
    let mut log = log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let msg = r.as_ref().err().map(|e| e.message.as_str());
    match &s {
        Ok(Settlement::Delivered) => log.delivery(d, "delivered", None),
        Ok(Settlement::Retry { .. }) => log.delivery(d, "retry", msg),
        Ok(Settlement::Failed { gave_up: true }) => log.delivery(d, "gave-up", msg),
        Ok(Settlement::Failed { gave_up: false }) => log.delivery(d, "failed", msg),
        Ok(Settlement::Unknown) => {}
        Err(e) => log.note("outbox", e),
    }
    s.unwrap_or(Settlement::Unknown)
}

/// Starts `n` workers.
pub fn spawn(
    n: usize,
    work: &Arc<Work>,
    sink: &Arc<dyn ChannelSink>,
    log: &Arc<Mutex<EventLog>>,
) -> Vec<JoinHandle<()>> {
    (0..n)
        .filter_map(|i| {
            let (work, sink, log) = (work.clone(), sink.clone(), log.clone());
            std::thread::Builder::new()
                .name(format!("events-delivery-{i}"))
                .spawn(move || run(&work, sink.as_ref(), &log))
                .ok()
        })
        .collect()
}

fn run(work: &Work, sink: &dyn ChannelSink, log: &Mutex<EventLog>) {
    loop {
        let lease = {
            let mut o = work.lock();
            loop {
                if work.stop.load(Ordering::Acquire) {
                    return;
                }
                let now = SystemTime::now();
                if let Some(l) = o.take_due(now, 1).pop() {
                    break l;
                }
                // Nothing journalled: wait for an enqueue or the stop (spec
                // 22 idle budget). Otherwise until the next retry is due,
                // looking again at least every IDLE_WAIT (the wall clock
                // may jump).
                o = match o.next_due() {
                    None => work
                        .cv
                        .wait(o)
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    Some(t) => {
                        let wait = t
                            .duration_since(now)
                            .map_or(Duration::ZERO, |d| d.min(IDLE_WAIT));
                        work.cv
                            .wait_timeout(o, wait.max(Duration::from_millis(1)))
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .0
                    }
                };
            }
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sink.deliver(&lease.delivery)
        }))
        .unwrap_or_else(|_| {
            Err(DeliveryError {
                retryable: false,
                message: "the channel failed (panic)".into(),
            })
        });
        settle(work, log, lease.seq, &lease.delivery, &r, SystemTime::now());
        // A retry may now be due earlier than another worker's wait.
        work.wake();
    }
}
