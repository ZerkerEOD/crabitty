//! Wake coalescing (renderer spec 11.1): any thread may wake a window many
//! times; the main thread is told at most once until it has looked. Pure
//! code; `mac` posts the wake to the main queue.

use std::sync::atomic::{AtomicBool, Ordering};

/// One pending wake.
#[derive(Debug, Default)]
pub(crate) struct WakeFlag {
    pending: AtomicBool,
}

impl WakeFlag {
    /// Marks a wake. Returns true when the caller must tell the main
    /// thread (no wake was pending).
    pub(crate) fn arm(&self) -> bool {
        !self.pending.swap(true, Ordering::AcqRel)
    }

    /// The main thread looks now: later wakes tell it again.
    pub(crate) fn take(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn many_wakes_post_once_until_taken() {
        let f = WakeFlag::default();
        assert!(f.arm());
        assert!(!f.arm());
        assert!(!f.arm());
        assert!(f.take());
        assert!(!f.take());
        assert!(f.arm());
    }

    #[test]
    fn threads_post_once() {
        let f = Arc::new(WakeFlag::default());
        let posted: usize = (0..8)
            .map(|_| {
                let f = Arc::clone(&f);
                std::thread::spawn(move || (0..1000).filter(|_| f.arm()).count())
            })
            .map(|h| h.join().unwrap())
            .sum();
        assert_eq!(posted, 1);
    }
}
