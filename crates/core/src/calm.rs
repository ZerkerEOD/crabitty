//! The calm rules of the status pills (`docs/specs/daily-driver.md` 4.3):
//! nothing in the tab strip, the window's status bar row or the
//! in-terminal client's status line may flicker.
//!
//! - **Hold** ([`ProgramsHold`]): the mark of the programs attached to a
//!   session stays until [`HOLD`] after the last one left, and shows the
//!   most programs attached at once during the last [`HOLD`] (and that one
//!   of them could type, when one could). A program that reads a pane for
//!   a moment every few seconds is one steady mark, not a pill that comes
//!   and goes.
//! - **Slot** ([`SlotMemory`]): a pill's room grows at once and shrinks
//!   only after its content has been narrower for [`SLOT_SHRINK`]. The
//!   window keeps the memory and hands the layout a minimum width per pill
//!   ([`crate::chrome::StatusChrome::min_width`]); the layout gives that
//!   room only where the strip has it.
//! - **Settle** ([`SETTLE`]): a plugin's item changes towards a more urgent
//!   tone at once, and any other change, its going included, at most once
//!   per [`SETTLE`] ([`crate::plugin_ui::StatusBoard`]).
//!
//! Every type here is pure: the times are passed in, nothing reads a
//! clock, so the window, the status bar row and the in-terminal client
//! share them and tests can walk through a minute in a loop.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// How long the mark of the programs stays after the last one left.
pub const HOLD: Duration = Duration::from_secs(10);

/// How long a pill's content must have been narrower before its room
/// shrinks.
pub const SLOT_SHRINK: Duration = Duration::from_secs(3);

/// The shortest time between two shown changes of a plugin's item, but
/// for a first appearance and a change towards a more urgent tone.
pub const SETTLE: Duration = Duration::from_secs(1);

// ================================================================ the hold

/// The most states the hold remembers.
const MAX_STEPS: usize = 256;

/// What the mark of the programs shows while it is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldMark {
    /// The most programs attached at once during the last [`HOLD`].
    pub count: usize,
    /// One of the programs attached during the last [`HOLD`] could type.
    pub can_type: bool,
    /// The programs attached now (0 while the mark is held after the last
    /// one left).
    pub attached: usize,
}

/// The mark of the programs, held ([`HOLD`]).
///
/// It is told what is attached each time that may have changed
/// ([`observe`](Self::observe)), and says what the mark shows at a moment
/// ([`mark`](Self::mark)) and when that can next change by time alone
/// ([`next_change`](Self::next_change)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramsHold {
    /// Each state (programs attached, one of them can type) from the time
    /// it began until the next one's; the last one holds now. Only the
    /// states that still count are kept.
    steps: VecDeque<(Instant, usize, bool)>,
}

impl ProgramsHold {
    /// A mark that shows nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `attached` programs are attached at `now`, and one of them can type
    /// when `can_type`. A time earlier than the last one told counts as
    /// that one.
    pub fn observe(&mut self, now: Instant, attached: usize, can_type: bool) {
        let can_type = can_type && attached > 0;
        let now = self.steps.back().map_or(now, |s| now.max(s.0));
        let same = self
            .steps
            .back()
            .is_some_and(|s| s.1 == attached && s.2 == can_type);
        if !same && !(self.steps.is_empty() && attached == 0) {
            self.steps.push_back((now, attached, can_type));
        }
        self.forget(now);
        // However fast programs come and go, the memory stays small: the
        // oldest states go first (the mark may then count a little low).
        while self.steps.len() > MAX_STEPS {
            self.steps.pop_front();
        }
    }

    /// Nothing is held any more (the session ended, the window became
    /// another account's guest).
    pub fn clear(&mut self) {
        self.steps.clear();
    }

    /// Drops the states that no longer count at `now`.
    fn forget(&mut self, now: Instant) {
        // A state that ended HOLD or longer ago no longer counts.
        while self.steps.len() >= 2 && now.saturating_duration_since(self.steps[1].0) >= HOLD {
            self.steps.pop_front();
        }
        // Nobody attached since HOLD or longer: nothing is held.
        if self.steps.len() == 1
            && self.steps[0].1 == 0
            && now.saturating_duration_since(self.steps[0].0) >= HOLD
        {
            self.steps.clear();
        }
    }

    /// What the mark shows at `now`; `None` when no program was attached
    /// during the last [`HOLD`].
    #[must_use]
    pub fn mark(&self, now: Instant) -> Option<HeldMark> {
        let last = self.steps.back()?;
        let mut count = 0;
        let mut can_type = false;
        for (i, s) in self.steps.iter().enumerate() {
            let ended = self.steps.get(i + 1).map(|n| n.0);
            if ended.is_some_and(|e| now.saturating_duration_since(e) >= HOLD) {
                continue;
            }
            count = count.max(s.1);
            can_type |= s.2;
        }
        (count > 0).then_some(HeldMark {
            count,
            can_type,
            attached: last.1,
        })
    }

    /// The next moment after `now` at which the mark changes by time alone
    /// (a state stops counting, the hold ends): the window asks for a wake
    /// then, so the mark leaves without any input.
    #[must_use]
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        self.steps
            .iter()
            .skip(1)
            .map(|s| s.0 + HOLD)
            .filter(|t| *t > now)
            .min()
    }
}

// ================================================================ the slot

/// Which pill a slot belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PillKey {
    /// The window's label (a session window's chip, a plain window's name).
    Label,
    /// The sharing pill.
    Sharing,
    /// The mark of the programs.
    Programs,
    /// A plugin's item.
    Plugin {
        /// The plugin's id.
        plugin: String,
        /// The item's id.
        item: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    /// The room the pill keeps.
    width: u32,
    /// Since when its content has been narrower than that.
    narrower_since: Option<Instant>,
}

/// The room each pill keeps ([`SLOT_SHRINK`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlotMemory {
    slots: BTreeMap<PillKey, Slot>,
}

impl SlotMemory {
    /// No pill keeps any room.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the pills shown at `now`, each with the width its content
    /// needs: a wider one keeps that at once, a narrower one keeps its
    /// room until its content has been narrower for [`SLOT_SHRINK`]. A
    /// pill that is no longer shown is forgotten. Returns whether a pill's
    /// room shrank (the strip must be drawn again).
    pub fn update(
        &mut self,
        now: Instant,
        pills: impl IntoIterator<Item = (PillKey, u32)>,
    ) -> bool {
        let mut next: BTreeMap<PillKey, Slot> = BTreeMap::new();
        let mut shrank = false;
        for (key, natural) in pills {
            let slot = match self.slots.get(&key) {
                None => Slot {
                    width: natural,
                    narrower_since: None,
                },
                Some(s) if natural >= s.width => Slot {
                    width: natural,
                    narrower_since: None,
                },
                Some(s) => {
                    let since = s.narrower_since.unwrap_or(now);
                    if now.saturating_duration_since(since) >= SLOT_SHRINK {
                        shrank = true;
                        Slot {
                            width: natural,
                            narrower_since: None,
                        }
                    } else {
                        Slot {
                            width: s.width,
                            narrower_since: Some(since),
                        }
                    }
                }
            };
            // Two pills of one key (an item for every window and one for
            // this one): the wider counts.
            if next.get(&key).is_some_and(|p| p.width >= slot.width) {
                continue;
            }
            next.insert(key, slot);
        }
        shrank |= self.slots.keys().any(|k| !next.contains_key(k));
        self.slots = next;
        shrank
    }

    /// The room `key` keeps; 0 for a pill it knows nothing of.
    #[must_use]
    pub fn width(&self, key: &PillKey) -> u32 {
        self.slots.get(key).map_or(0, |s| s.width)
    }

    /// When a pill's room may shrink next.
    #[must_use]
    pub fn next_change(&self) -> Option<Instant> {
        self.slots
            .values()
            .filter_map(|s| s.narrower_since.map(|t| t + SLOT_SHRINK))
            .min()
    }

    /// `key` forgets its room: a change the person made themselves (a new
    /// name) shows at once, with no room kept for the old one.
    pub fn forget(&mut self, key: &PillKey) {
        self.slots.remove(key);
    }

    /// Every pill forgets its room (the pills changed what they show).
    pub fn clear(&mut self) {
        self.slots.clear();
    }
}

#[cfg(test)]
#[path = "calm_tests.rs"]
mod tests;
