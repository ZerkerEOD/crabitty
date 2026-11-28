//! Per-plugin event queues with backpressure (spec 6.5).
//!
//! Each subscribed plugin has a bounded queue. Producers (the host thread
//! for core events, pane IO threads for output lines through
//! `OutputSink`) never block on the plugin: when the queue is full, events
//! are dropped and counted (with their kinds), and the plugin receives one
//! `lost` event before the next batch. Batches are delivered at most every
//! [`BATCH_INTERVAL`], on the plugin's worker.

use std::collections::VecDeque;
use std::time::Duration;

use crabitty_core::plugins::CoreEvent;

use crate::bindings::plugin::crabitty::plugin::events::{Event, Kinds};

/// Most queued events per plugin.
pub const MAX_EVENTS: usize = 1024;
/// Most queued bytes of event text per plugin.
pub const MAX_BYTES: usize = 1 << 20;
/// Most events in one `on-events` call.
pub const MAX_BATCH: usize = 256;
/// Shortest interval between two `on-events` calls of one plugin.
pub const BATCH_INTERVAL: Duration = Duration::from_millis(16);
/// Longest output line delivered (bytes; longer lines are cut and end with
/// U+2026).
pub const MAX_LINE: usize = 4096;

/// A queue of events of type `E` with a size estimate per event.
#[derive(Debug)]
pub struct EventQueue<E> {
    queue: VecDeque<(E, usize)>,
    bytes: usize,
    lost: u64,
    lost_kinds: u8,
}

impl<E> Default for EventQueue<E> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            bytes: 0,
            lost: 0,
            lost_kinds: 0,
        }
    }
}

/// One delivery.
#[derive(Debug, PartialEq, Eq)]
pub struct Batch<E> {
    /// Events lost since the last batch (delivered first as `lost`).
    pub lost: u64,
    /// The kinds of the lost events ([`Kinds`] bits).
    pub lost_kinds: u8,
    /// Events, oldest first.
    pub events: Vec<E>,
}

impl<E> EventQueue<E> {
    /// Adds an event of about `size` bytes, or counts it lost.
    pub fn push(&mut self, event: E, size: usize) {
        self.push_kind(event, size, 0);
    }

    /// Adds an event of `kind` ([`Kinds`] bits), or counts it lost.
    pub fn push_kind(&mut self, event: E, size: usize, kind: u8) {
        if self.queue.len() >= MAX_EVENTS || self.bytes + size > MAX_BYTES {
            self.lost += 1;
            self.lost_kinds |= kind;
            return;
        }
        self.bytes += size;
        self.queue.push_back((event, size));
    }

    /// Counts `n` events of `kind` lost elsewhere (the core's command log
    /// gap).
    pub fn add_lost(&mut self, n: u64, kind: u8) {
        self.lost += n;
        self.lost_kinds |= kind;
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
            lost_kinds: std::mem::take(&mut self.lost_kinds),
            events,
        })
    }

    /// Room left: events and bytes.
    pub fn room(&self) -> (usize, usize) {
        (
            MAX_EVENTS.saturating_sub(self.queue.len()),
            MAX_BYTES.saturating_sub(self.bytes),
        )
    }

    /// Queued events.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Nothing queued and nothing lost.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.lost == 0
    }

    /// Drops everything (unsubscribe, deactivation).
    pub fn clear(&mut self) {
        self.queue.clear();
        self.bytes = 0;
        self.lost = 0;
        self.lost_kinds = 0;
    }
}

/// The [`Kinds`] bit of a kind.
pub fn bit(k: Kinds) -> u8 {
    // `Kinds` is one byte (asserted by the generated code); find the bit by
    // the documented order.
    const ORDER: [Kinds; 8] = [
        Kinds::PANES,
        Kinds::PANE_STATE,
        Kinds::COMMANDS,
        Kinds::OUTPUT,
        Kinds::BELL,
        Kinds::SETTINGS,
        Kinds::APPEARANCE,
        Kinds::RECORDING,
    ];
    let mut out = 0u8;
    for (i, o) in ORDER.iter().enumerate() {
        if k.contains(*o) {
            out |= 1 << i;
        }
    }
    out
}

/// [`Kinds`] from bits.
pub fn kinds(bits: u8) -> Kinds {
    const ORDER: [Kinds; 8] = [
        Kinds::PANES,
        Kinds::PANE_STATE,
        Kinds::COMMANDS,
        Kinds::OUTPUT,
        Kinds::BELL,
        Kinds::SETTINGS,
        Kinds::APPEARANCE,
        Kinds::RECORDING,
    ];
    let mut k = Kinds::empty();
    for (i, o) in ORDER.iter().enumerate() {
        if bits & (1 << i) != 0 {
            k |= *o;
        }
    }
    k
}

/// The kind a core event belongs to and the pane it concerns.
pub fn kind_of(e: &CoreEvent) -> Option<(Kinds, Option<u64>)> {
    Some(match e {
        CoreEvent::PaneOpened { pane, .. } => (Kinds::PANES, Some(pane.0)),
        CoreEvent::PaneClosed(p) => (Kinds::PANES, Some(p.0)),
        CoreEvent::PaneFocused(p) => (Kinds::PANE_STATE, Some(p.0)),
        CoreEvent::TitleChanged(p, _) => (Kinds::PANE_STATE, Some(p.0)),
        CoreEvent::CwdChanged(p, _) => (Kinds::PANE_STATE, Some(p.0)),
        CoreEvent::Bell(p) => (Kinds::BELL, Some(p.0)),
        CoreEvent::ConfigReloaded => (Kinds::SETTINGS, None),
        CoreEvent::Appearance(_) => (Kinds::APPEARANCE, None),
        CoreEvent::UriOpened(_) => return None,
    })
}

/// Rough size of an event's text.
pub fn size_of(e: &Event) -> usize {
    match e {
        Event::TitleChanged((_, s)) | Event::CwdChanged((_, s)) => 32 + s.len(),
        Event::Output(o) => 32 + o.lines.iter().map(|l| l.len() + 8).sum::<usize>(),
        Event::CommandFinished(c) => {
            96 + c.command_line.as_ref().map_or(0, String::len)
                + c.cwd.as_ref().map_or(0, String::len)
        }
        Event::PaneOpened(p) => 96 + p.title.len() + p.cwd.as_ref().map_or(0, String::len),
        Event::Recorded(r) => 32 + r.data.len(),
        _ => 32,
    }
}

/// Cuts an output line to [`MAX_LINE`] bytes on a character boundary,
/// ending a cut line with U+2026.
pub fn clip_line(s: &str) -> String {
    if s.len() <= MAX_LINE {
        return s.to_owned();
    }
    let mut end = MAX_LINE - '\u{2026}'.len_utf8();
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\u{2026}", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_counts_losses() {
        let mut q = EventQueue::default();
        for i in 0..MAX_EVENTS + 10 {
            q.push_kind(i, 1, bit(Kinds::BELL));
        }
        let b = q.take_batch().unwrap();
        assert_eq!(b.lost, 10);
        assert_eq!(kinds(b.lost_kinds), Kinds::BELL);
        assert_eq!(b.events.len(), MAX_BATCH);
        let mut big = EventQueue::default();
        big.push("a", MAX_BYTES);
        big.push("b", 1);
        assert_eq!(big.take_batch().unwrap().lost, 1);
        assert!(big.take_batch().is_none());
    }

    #[test]
    fn bits_round_trip_and_lines_are_cut() {
        let k = Kinds::OUTPUT | Kinds::RECORDING | Kinds::PANES;
        assert_eq!(kinds(bit(k)), k);
        let long = "é".repeat(5000);
        let c = clip_line(&long);
        assert!(c.len() <= MAX_LINE && c.ends_with('\u{2026}'));
        assert_eq!(clip_line("short"), "short");
    }
}
