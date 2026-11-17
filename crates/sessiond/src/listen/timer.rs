//! Deadlines of unpaired connections (supporter-services spec 6.3, 7.3):
//! one timer thread per listener service shuts a transport down when its
//! deadline passes, so a read blocked in it returns. It sleeps while
//! nothing is armed (no periodic wake-up, spec 22 idle budget).

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

use hermitty_session_transport::ShutdownHandle;

#[derive(Default)]
struct State {
    armed: BTreeMap<(Instant, u64), ShutdownHandle>,
    next: u64,
    stopped: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

/// The timer; cloning shares it. [`Timer::stop`] ends its thread.
#[derive(Clone)]
pub(crate) struct Timer(Arc<Shared>);

impl std::fmt::Debug for Timer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Timer")
    }
}

impl Timer {
    /// Starts the timer thread.
    pub(crate) fn start() -> std::io::Result<Self> {
        let t = Self(Arc::new(Shared::default()));
        let shared = Arc::clone(&t.0);
        std::thread::Builder::new()
            .name("listen-deadlines".into())
            .spawn(move || run(&shared))?;
        Ok(t)
    }

    /// Shuts `h` down at `deadline` unless the guard is dropped first.
    pub(crate) fn arm(&self, deadline: Instant, h: ShutdownHandle) -> Armed {
        let mut s = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (deadline, s.next);
        s.next += 1;
        if s.stopped {
            // The service is stopping: end the connection now.
            drop(s);
            h.shutdown();
        } else {
            s.armed.insert(key, h);
            drop(s);
            self.0.cv.notify_all();
        }
        Armed {
            timer: Arc::clone(&self.0),
            key,
        }
    }

    /// Ends the thread, shutting down everything still armed.
    pub(crate) fn stop(&self) {
        let armed = {
            let mut s = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
            s.stopped = true;
            std::mem::take(&mut s.armed)
        };
        self.0.cv.notify_all();
        for h in armed.into_values() {
            h.shutdown();
        }
    }
}

fn run(t: &Shared) {
    let mut s = t.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if s.stopped {
            return;
        }
        let now = Instant::now();
        s = match s.armed.keys().next().copied() {
            None => t.cv.wait(s).unwrap_or_else(PoisonError::into_inner),
            Some(k) if k.0 <= now => {
                let h = s.armed.remove(&k);
                drop(s);
                if let Some(h) = h {
                    h.shutdown();
                }
                t.state.lock().unwrap_or_else(PoisonError::into_inner)
            }
            Some(k) => {
                t.cv.wait_timeout(s, k.0 - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
    }
}

/// An armed deadline; dropping it disarms.
pub(crate) struct Armed {
    timer: Arc<Shared>,
    key: (Instant, u64),
}

impl Drop for Armed {
    fn drop(&mut self) {
        self.timer
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .armed
            .remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    fn counter() -> (Arc<AtomicUsize>, ShutdownHandle) {
        let n = Arc::new(AtomicUsize::new(0));
        let m = Arc::clone(&n);
        (
            n,
            ShutdownHandle::new(move || {
                m.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    fn wait_for(n: &AtomicUsize, want: usize) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if n.load(Ordering::SeqCst) == want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn fires_at_the_deadline_not_after_disarming_and_all_at_stop() {
        let t = Timer::start().unwrap();
        let (fired, h) = counter();
        let _a = t.arm(Instant::now() + Duration::from_millis(20), h);
        assert!(wait_for(&fired, 1));
        let (quiet, h) = counter();
        drop(t.arm(Instant::now() + Duration::from_millis(20), h));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(quiet.load(Ordering::SeqCst), 0);
        let (pending, h) = counter();
        let _b = t.arm(Instant::now() + Duration::from_secs(3600), h);
        t.stop();
        assert_eq!(pending.load(Ordering::SeqCst), 1);
        let (late, h) = counter();
        let _c = t.arm(Instant::now() + Duration::from_secs(3600), h);
        assert_eq!(
            late.load(Ordering::SeqCst),
            1,
            "armed after stop: ended at once"
        );
    }
}
