//! Per-plugin event queues with backpressure (spec 6.5).
//!
//! Each subscribed plugin has a bounded queue. Producers (the host thread
//! for core events, pane IO threads for output lines through
//! `OutputSink`) never block: when the queue is full, events are dropped
//! and counted, and the plugin receives one `lost` event before the next
//! batch. Batches are delivered at most every [`BATCH_INTERVAL`].

use std::collections::VecDeque;
use std::time::Duration;

/// Most queued events per plugin.
pub const MAX_EVENTS: usize = 1024;
/// Most queued bytes of event text per plugin.
pub const MAX_BYTES: usize = 1 << 20;
/// Most events in one `on-events` call.
pub const MAX_BATCH: usize = 256;
/// Shortest interval between two `on-events` calls of one plugin.
pub const BATCH_INTERVAL: Duration = Duration::from_millis(16);

/// A queue of events of type `E` with a size estimate per event.
#[derive(Debug)]
pub struct EventQueue<E> {
    queue: VecDeque<(E, usize)>,
    bytes: usize,
    lost: u64,
}

impl<E> Default for EventQueue<E> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            bytes: 0,
            lost: 0,
        }
    }
}

/// One delivery.
#[derive(Debug, PartialEq, Eq)]
pub struct Batch<E> {
    /// Events lost since the last batch (delivered first as `lost`).
    pub lost: u64,
    /// Events, oldest first.
    pub events: Vec<E>,
}

impl<E> EventQueue<E> {
    /// Adds an event of about `size` bytes, or counts it lost.
    pub fn push(&mut self, event: E, size: usize) {
        if self.queue.len() >= MAX_EVENTS || self.bytes + size > MAX_BYTES {
            self.lost += 1;
            return;
        }
        self.bytes += size;
        self.queue.push_back((event, size));
    }

    /// Takes up to [`MAX_BATCH`] events and the loss count.
    pub fn take_batch(&mut self) -> Option<Batch<E>> {
        if self.queue.is_empty() && self.lost == 0 {
            return None;
        }
        let n = self.queue.len().min(MAX_BATCH);
        let events = self
            .queue
            .drain(..n)
            .map(|(e, s)| {
                self.bytes -= s;
                e
            })
            .collect();
        Some(Batch {
            lost: std::mem::take(&mut self.lost),
            events,
        })
    }

    /// Queued events.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Nothing queued and nothing lost.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.lost == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_counts_losses() {
        let mut q = EventQueue::default();
        for i in 0..MAX_EVENTS + 10 {
            q.push(i, 1);
        }
        let b = q.take_batch().unwrap();
        assert_eq!(b.lost, 10);
        assert_eq!(b.events.len(), MAX_BATCH);
        let mut big = EventQueue::default();
        big.push("a", MAX_BYTES);
        big.push("b", 1);
        assert_eq!(big.take_batch().unwrap().lost, 1);
        assert!(big.take_batch().is_none());
    }
}
