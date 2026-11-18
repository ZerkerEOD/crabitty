//! The core's threads and its runtime-free futures (mobile spec 11.1,
//! 12.1; W0 complete).
//!
//! UniFFI async methods await a [`Completion`]: a one-shot future that a
//! core thread completes. There is no async runtime (Phase 6 spec 3.6);
//! the work runs on the bounded [`Pool`]. Dropping a `Completion` (a
//! cancelled coroutine or task) does not stop work already started; each
//! operation is bounded by its own deadline (11.1).

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::error::CoreError;

// ------------------------------------------------------------------ clock

/// The core's clock (tests use `testing::ManualClock`).
pub trait Clock: Send + Sync {
    /// Wall-clock time, ms since the Unix epoch (tickets, expiries, files).
    fn now_ms(&self) -> u64;
    /// Monotonic time (deadlines, grace timers).
    fn now(&self) -> Instant;
}

/// The system clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

// ------------------------------------------------------------- completion

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Slot<T> {
    value: Option<Result<T, CoreError>>,
    waker: Option<Waker>,
    /// The completer is gone (completed or dropped).
    done: bool,
}

/// The future side of a one-shot result: resolves to `Ok(T)` or a
/// [`CoreError`]; to `CoreError::Internal` when its [`Completer`] is
/// dropped without completing (a worker that panicked).
pub struct Completion<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

/// The completing side.
pub struct Completer<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

/// A connected [`Completer`] and [`Completion`].
#[must_use]
pub fn completion<T>() -> (Completer<T>, Completion<T>) {
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        waker: None,
        done: false,
    }));
    (
        Completer {
            slot: Arc::clone(&slot),
        },
        Completion { slot },
    )
}

impl<T> Completion<T> {
    /// An already resolved completion.
    #[must_use]
    pub fn ready(v: Result<T, CoreError>) -> Self {
        let (c, f) = completion();
        c.complete(v);
        f
    }

    /// An already failed completion.
    #[must_use]
    pub fn err(e: CoreError) -> Self {
        Self::ready(Err(e))
    }

    /// W0 stubs: `CoreError::NotImplemented`.
    #[must_use]
    pub fn not_implemented() -> Self {
        Self::err(CoreError::NotImplemented)
    }

    /// Blocks the calling thread until resolved (host tests and core
    /// threads only; never on a UI thread).
    pub fn wait(self, timeout: Duration) -> Result<T, CoreError> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let mut s = lock(&self.slot);
                if let Some(v) = s.value.take() {
                    return v;
                }
                if s.done {
                    return Err(CoreError::internal("the operation was abandoned"));
                }
            }
            if Instant::now() >= deadline {
                return Err(CoreError::internal("timed out waiting for the operation"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl<T> Future for Completion<T> {
    type Output = Result<T, CoreError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut s = lock(&self.slot);
        if let Some(v) = s.value.take() {
            return Poll::Ready(v);
        }
        if s.done {
            return Poll::Ready(Err(CoreError::internal("the operation was abandoned")));
        }
        match &s.waker {
            Some(w) if w.will_wake(cx.waker()) => {}
            _ => s.waker = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

impl<T> Completer<T> {
    /// Resolves the future and wakes its task.
    pub fn complete(self, v: Result<T, CoreError>) {
        let waker = {
            let mut s = lock(&self.slot);
            s.value = Some(v);
            s.done = true;
            s.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
        // `Drop` sees `done` and does nothing more.
    }
}

impl<T> Drop for Completer<T> {
    fn drop(&mut self) {
        let waker = {
            let mut s = lock(&self.slot);
            if s.done {
                return;
            }
            s.done = true;
            s.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

// ------------------------------------------------------------------- pool

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Queue {
    jobs: VecDeque<Job>,
    idle: usize,
    workers: Vec<JoinHandle<()>>,
    closed: bool,
}

struct PoolShared {
    queue: Mutex<Queue>,
    ready: Condvar,
    max: usize,
}

/// Bounded worker threads for async methods (12.1: up to 8). Threads are
/// started on demand and live until [`Pool::shutdown`].
pub struct Pool {
    shared: Arc<PoolShared>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("max", &self.shared.max)
            .finish_non_exhaustive()
    }
}

/// The core pool's size (12.1).
pub const POOL_THREADS: usize = 8;

impl Default for Pool {
    fn default() -> Self {
        Self::new(POOL_THREADS)
    }
}

impl Pool {
    /// A pool of at most `max` threads (at least one).
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            shared: Arc::new(PoolShared {
                queue: Mutex::new(Queue {
                    jobs: VecDeque::new(),
                    idle: 0,
                    workers: Vec::new(),
                    closed: false,
                }),
                ready: Condvar::new(),
                max: max.max(1),
            }),
        }
    }

    /// Queues `job`; fails once the pool is shut down.
    pub fn spawn(&self, job: impl FnOnce() + Send + 'static) -> Result<(), CoreError> {
        let mut q = lock(&self.shared.queue);
        if q.closed {
            return Err(CoreError::internal("the core is shutting down"));
        }
        q.jobs.push_back(Box::new(job));
        if q.idle == 0 && q.workers.len() < self.shared.max {
            let shared = Arc::clone(&self.shared);
            let n = q.workers.len();
            let handle = std::thread::Builder::new()
                .name(format!("core-{n}"))
                .spawn(move || worker(&shared))
                .map_err(|e| CoreError::internal(format!("no worker thread: {e}")))?;
            q.workers.push(handle);
        } else {
            self.shared.ready.notify_one();
        }
        Ok(())
    }

    /// Runs `f` on the pool and completes the returned future with its
    /// result. A panic in `f` resolves the future to `CoreError::Internal`.
    pub fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
    ) -> Completion<T> {
        let (c, fut) = completion();
        match self.spawn(move || c.complete(f())) {
            Ok(()) => fut,
            Err(e) => Completion::err(e),
        }
    }

    /// Stops taking jobs, lets queued jobs finish and joins the threads
    /// for at most `budget` (12.2: 2 s); threads still busy after it are
    /// left to end on their own.
    pub fn shutdown(&self, budget: Duration) {
        let workers = {
            let mut q = lock(&self.shared.queue);
            q.closed = true;
            std::mem::take(&mut q.workers)
        };
        self.shared.ready.notify_all();
        let deadline = Instant::now() + budget;
        for w in workers {
            while !w.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            if w.is_finished() {
                let _ = w.join();
            }
        }
    }
}

fn worker(shared: &PoolShared) {
    loop {
        let job = {
            let mut q = lock(&shared.queue);
            loop {
                if let Some(j) = q.jobs.pop_front() {
                    break j;
                }
                if q.closed {
                    return;
                }
                q.idle += 1;
                q = shared.ready.wait(q).unwrap_or_else(PoisonError::into_inner);
                q.idle -= 1;
            }
        };
        // A panicking job drops its `Completer`, which resolves its future
        // to an error; the worker survives.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    struct Flag(AtomicUsize);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll_once<T>(f: &mut Completion<T>, flag: &Arc<Flag>) -> Poll<Result<T, CoreError>> {
        let waker = Waker::from(Arc::clone(flag));
        let mut cx = Context::from_waker(&waker);
        Pin::new(f).poll(&mut cx)
    }

    #[test]
    fn a_completion_wakes_its_task_once_completed() {
        let flag = Arc::new(Flag(AtomicUsize::new(0)));
        let (c, mut f) = completion::<u32>();
        assert!(poll_once(&mut f, &flag).is_pending());
        c.complete(Ok(7));
        assert_eq!(flag.0.load(Ordering::SeqCst), 1);
        assert_eq!(poll_once(&mut f, &flag), Poll::Ready(Ok(7)));
    }

    #[test]
    fn a_dropped_completer_resolves_to_an_error() {
        let flag = Arc::new(Flag(AtomicUsize::new(0)));
        let (c, mut f) = completion::<u32>();
        assert!(poll_once(&mut f, &flag).is_pending());
        drop(c);
        assert_eq!(flag.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            poll_once(&mut f, &flag),
            Poll::Ready(Err(CoreError::Internal { .. }))
        ));
        assert_eq!(
            Completion::<u8>::not_implemented().wait(Duration::from_secs(1)),
            Err(CoreError::NotImplemented)
        );
    }

    #[test]
    fn the_pool_runs_jobs_on_at_most_max_threads() {
        let pool = Pool::new(2);
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let futures: Vec<_> = (0..8)
            .map(|i| {
                let (running, peak) = (Arc::clone(&running), Arc::clone(&peak));
                pool.run(move || {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(i)
                })
            })
            .collect();
        let got: Vec<u32> = futures
            .into_iter()
            .map(|f| f.wait(Duration::from_secs(10)).unwrap())
            .collect();
        assert_eq!(got, (0..8).collect::<Vec<_>>());
        assert!(peak.load(Ordering::SeqCst) <= 2);
        pool.shutdown(Duration::from_secs(2));
        assert!(pool.spawn(|| {}).is_err());
        assert!(matches!(
            pool.run(|| Ok(1)).wait(Duration::from_secs(1)),
            Err(CoreError::Internal { .. })
        ));
    }

    #[test]
    fn a_panicking_job_fails_its_future_and_the_pool_survives() {
        let pool = Pool::new(1);
        let f = pool.run::<u8>(|| panic!("boom"));
        assert!(matches!(
            f.wait(Duration::from_secs(5)),
            Err(CoreError::Internal { .. })
        ));
        assert_eq!(pool.run(|| Ok(3)).wait(Duration::from_secs(5)), Ok(3));
        pool.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn the_system_clock_is_after_2026() {
        assert!(SystemClock.now_ms() > 1_767_225_600_000);
    }
}
