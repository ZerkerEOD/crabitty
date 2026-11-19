//! Handshake deadlines (spec 5.1, 6.3: 10 s): one shared timer thread shuts
//! a stream down when its deadline passes, so a handshake blocked in a read
//! or write returns. Started on first use; it sleeps while nothing is armed.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, Once, PoisonError};
use std::time::Instant;

use crabitty_session_transport::ShutdownHandle;

struct Timers {
    armed: Mutex<BTreeMap<(Instant, u64), ShutdownHandle>>,
    cv: Condvar,
    next: AtomicU64,
}

static TIMERS: Timers = Timers {
    armed: Mutex::new(BTreeMap::new()),
    cv: Condvar::new(),
    next: AtomicU64::new(0),
};

fn timers() -> &'static Timers {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        // Without the thread a deadline only bounds the steps between
        // reads (the handshake loop checks it itself).
        drop(
            std::thread::Builder::new()
                .name("tls-deadlines".into())
                .spawn(|| run(&TIMERS)),
        );
    });
    &TIMERS
}

fn run(t: &'static Timers) {
    let mut armed = t.armed.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let now = Instant::now();
        let first = armed.keys().next().copied();
        armed = match first {
            None => t.cv.wait(armed).unwrap_or_else(PoisonError::into_inner),
            Some(k) if k.0 <= now => {
                let h = armed.remove(&k);
                drop(armed);
                if let Some(h) = h {
                    h.shutdown();
                }
                t.armed.lock().unwrap_or_else(PoisonError::into_inner)
            }
            Some(k) => {
                t.cv.wait_timeout(armed, k.0 - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
    }
}

/// An armed deadline; dropping it disarms.
pub(crate) struct Armed {
    key: (Instant, u64),
}

/// Shuts `h` down at `deadline` unless the returned guard is dropped first.
pub(crate) fn arm(deadline: Instant, h: ShutdownHandle) -> Armed {
    let t = timers();
    let key = (deadline, t.next.fetch_add(1, Ordering::Relaxed));
    t.armed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, h);
    t.cv.notify_all();
    Armed { key }
}

impl Drop for Armed {
    fn drop(&mut self) {
        timers()
            .armed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::*;

    #[test]
    fn fires_at_the_deadline_and_not_after_disarming() {
        let fired = Arc::new(AtomicBool::new(false));
        let f = fired.clone();
        let _a = arm(
            Instant::now() + Duration::from_millis(20),
            ShutdownHandle::new(move || f.store(true, Ordering::SeqCst)),
        );
        let quiet = Arc::new(AtomicBool::new(false));
        let q = quiet.clone();
        drop(arm(
            Instant::now() + Duration::from_millis(20),
            ShutdownHandle::new(move || q.store(true, Ordering::SeqCst)),
        ));
        let until = Instant::now() + Duration::from_secs(5);
        while !fired.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(fired.load(Ordering::SeqCst));
        assert!(!quiet.load(Ordering::SeqCst));
    }
}
