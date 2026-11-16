//! Wake coalescing for [`hermitty_core::Waker`] (renderer spec section 4.3).
//! Pure code; the Win32 layer supplies the poster (`PostMessageW` of a
//! private message to the window).
//!
//! A posted message is used rather than `PostThreadMessageW` because
//! thread messages are not dispatched while a modal loop runs (window
//! move and resize; Microsoft Learn, `PostThreadMessageW` remarks), and a
//! window message is.
//!
//! The pane threads may start before the window exists (spec section 12),
//! so the target is set later; a wake before that is remembered and posted
//! when the target arrives.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The coalescing state shared by the waker and the UI thread.
#[derive(Debug, Default)]
pub(crate) struct WakeSlot {
    pending: AtomicBool,
    target: OnceLock<isize>,
}

impl WakeSlot {
    /// From any thread: posts unless a wake is already pending. `post`
    /// returns false if posting failed (the flag is then cleared so a later
    /// wake retries).
    pub(crate) fn wake(&self, post: impl Fn(isize) -> bool) {
        if self.pending.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(&t) = self.target.get()
            && !post(t)
        {
            self.pending.store(false, Ordering::SeqCst);
        }
    }

    /// UI thread, once the window exists: sets the target and posts a wake
    /// that arrived before it.
    pub(crate) fn set_target(&self, target: isize, post: impl Fn(isize) -> bool) {
        if self.target.set(target).is_err() {
            return;
        }
        if self.pending.load(Ordering::SeqCst) && !post(target) {
            self.pending.store(false, Ordering::SeqCst);
        }
    }

    /// UI thread, on receiving the wake message, before calling
    /// `on_wake`: later wakes post again.
    pub(crate) fn acknowledge(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn coalesces_until_acknowledged() {
        let posts = AtomicUsize::new(0);
        let post = |t: isize| {
            assert_eq!(t, 7);
            posts.fetch_add(1, Ordering::SeqCst);
            true
        };
        let s = WakeSlot::default();
        s.set_target(7, post);
        s.wake(post);
        s.wake(post);
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        s.acknowledge();
        s.wake(post);
        assert_eq!(posts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn wake_before_target_is_kept() {
        let posts = AtomicUsize::new(0);
        let post = |_| {
            posts.fetch_add(1, Ordering::SeqCst);
            true
        };
        let s = WakeSlot::default();
        s.wake(post);
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        s.set_target(1, post);
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        // A second target is ignored.
        s.set_target(2, post);
        assert_eq!(posts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_post_retries() {
        let s = WakeSlot::default();
        s.set_target(1, |_| true);
        s.wake(|_| false);
        let posted = AtomicBool::new(false);
        s.wake(|_| {
            posted.store(true, Ordering::SeqCst);
            true
        });
        assert!(posted.load(Ordering::SeqCst));
    }

    #[test]
    fn many_threads_one_post() {
        let s = Arc::new(WakeSlot::default());
        let posts = Arc::new(AtomicUsize::new(0));
        s.set_target(1, |_| true);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let s = Arc::clone(&s);
                let posts = Arc::clone(&posts);
                std::thread::spawn(move || {
                    for _ in 0..1000 {
                        s.wake(|_| {
                            posts.fetch_add(1, Ordering::SeqCst);
                            true
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(posts.load(Ordering::SeqCst), 1);
    }
}
