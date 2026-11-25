//! Position pins: a bounded table of positions of the primary screen that
//! an embedder asks the engine to follow.
//!
//! A pin names a row by its id and a column. Within one geometry epoch the
//! row id of a pin never changes: nothing here runs when a row scrolls, and
//! a pin whose row left the scrollback is found dead when it is next asked
//! for. A resize carries every live pin through the reflow, next to the
//! image anchors, and gives it its row id of the new epoch. Clearing the
//! scrollback (ED 3) and a full reset end the pins on the rows they remove.
//!
//! The table is a fixed number of small slots ([`Terminal::MAX_PINS`]) that
//! are reused; a full table refuses new pins. Pins are not saved state, are
//! in no snapshot and reach no client.

use super::{TermState, Terminal};
use crate::grid::ops::ReflowMark;
use crate::grid::{Grid, RowId};

/// A handle on a pinned position ([`Terminal::pin`]). A handle is only
/// meaningful to the terminal that gave it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pin(u32);

/// Why a pin has no position any more ([`Terminal::pin_loss`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PinLoss {
    /// Its row left the scrollback at the scrollback limits.
    Evicted,
    /// Its row was removed: the scrollback was cleared, the terminal was
    /// reset, or a resize dropped the row.
    Erased,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Not in use; the value is the next free slot plus one (0: none).
    Free(u16),
    Live,
    Lost(PinLoss),
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    row: u64,
    col: u16,
    /// Changes each time the slot is given out, so a handle kept after
    /// `unpin` does not name the slot's next pin.
    generation: u16,
    state: State,
}

/// The pin table of one terminal.
#[derive(Clone, Debug, Default)]
pub(crate) struct PinTable {
    /// Grows to at most [`Terminal::MAX_PINS`] slots and never shrinks.
    slots: Vec<Slot>,
    /// First free slot plus one (0: none).
    free: u16,
    /// Slots in use (live or lost and not yet released).
    used: u16,
}

impl PinTable {
    fn slot(&self, pin: Pin) -> Option<&Slot> {
        let s = self.slots.get((pin.0 & 0xFFFF) as usize)?;
        (s.generation == (pin.0 >> 16) as u16 && !matches!(s.state, State::Free(_))).then_some(s)
    }

    fn add(&mut self, row: u64, col: u16) -> Option<Pin> {
        let index = if self.free != 0 {
            let i = usize::from(self.free - 1);
            let State::Free(next) = self.slots[i].state else {
                // The free list only links free slots.
                return None;
            };
            self.free = next;
            i
        } else if self.slots.len() < Terminal::MAX_PINS {
            self.slots.push(Slot {
                row: 0,
                col: 0,
                generation: 0,
                state: State::Free(0),
            });
            self.slots.len() - 1
        } else {
            return None;
        };
        let s = &mut self.slots[index];
        s.row = row;
        s.col = col;
        s.generation = s.generation.wrapping_add(1);
        s.state = State::Live;
        self.used += 1;
        Some(Pin(u32::from(s.generation) << 16 | index as u32))
    }

    fn remove(&mut self, pin: Pin) {
        if self.slot(pin).is_none() {
            return;
        }
        let index = (pin.0 & 0xFFFF) as usize;
        self.slots[index].state = State::Free(self.free);
        self.free = index as u16 + 1;
        self.used -= 1;
    }

    /// Where a pin stands in `grid`: its position, or why it has none.
    fn look(&self, grid: &Grid, pin: Pin) -> Option<Result<(RowId, u16), PinLoss>> {
        let s = self.slot(pin)?;
        Some(match s.state {
            State::Lost(why) => Err(why),
            _ if s.row < grid.oldest_row_id().0 => Err(PinLoss::Evicted),
            _ if grid.row_by_id(RowId(s.row)).is_none() => Err(PinLoss::Erased),
            _ => Ok((RowId(s.row), s.col)),
        })
    }

    /// Ends every live pin on the rows `rows` as erased.
    pub(super) fn erase_rows(&mut self, rows: std::ops::Range<u64>) {
        if self.used == 0 || rows.is_empty() {
            return;
        }
        for s in &mut self.slots {
            if s.state == State::Live && rows.contains(&s.row) {
                s.state = State::Lost(PinLoss::Erased);
            }
        }
    }

    /// Before a resize of `grid` (the primary screen): appends one reflow
    /// mark per live pin whose row is stored, in slot order, and ends the
    /// others.
    pub(super) fn push_marks(&mut self, grid: &Grid, marks: &mut Vec<ReflowMark>) {
        if self.used == 0 {
            return;
        }
        let first = grid.oldest_row_id().0;
        let history = grid.history_len() as u64;
        let stored = history + u64::from(grid.size().rows);
        for s in &mut self.slots {
            if s.state != State::Live {
                continue;
            }
            match s.row.checked_sub(first) {
                None => s.state = State::Lost(PinLoss::Evicted),
                Some(i) if i >= stored => s.state = State::Lost(PinLoss::Erased),
                Some(i) => marks.push(ReflowMark {
                    row: i as i64 - history as i64,
                    col: s.col,
                    alive: true,
                }),
            }
        }
    }

    /// After the resize: `marks` are the marks [`PinTable::push_marks`]
    /// appended, remapped.
    pub(super) fn apply_marks(&mut self, grid: &Grid, marks: &[ReflowMark]) {
        let history = grid.history_len() as i64;
        let top = grid.active_row_id(0).0;
        let mut marks = marks.iter();
        for s in &mut self.slots {
            if s.state != State::Live {
                continue;
            }
            let Some(m) = marks.next() else {
                s.state = State::Lost(PinLoss::Erased);
                continue;
            };
            if m.alive {
                s.row = top.saturating_add_signed(m.row);
                s.col = m.col;
            } else if m.row < -history {
                // Above the oldest row kept: the scrollback limits.
                s.state = State::Lost(PinLoss::Evicted);
            } else {
                s.state = State::Lost(PinLoss::Erased);
            }
        }
    }
}

impl TermState {
    /// ED 3: the scrollback of the active screen goes, and the pins on it.
    pub(super) fn clear_history_and_pins(&mut self) {
        let before = self.primary.oldest_row_id().0;
        self.grid_mut().clear_history();
        self.pins.erase_rows(before..self.primary.oldest_row_id().0);
    }

    /// RIS: the primary screen starts again, and every pin on it ends.
    pub(super) fn reset_primary_and_pins(&mut self) {
        let before = self.primary.oldest_row_id().0;
        self.primary.reset();
        self.pins.erase_rows(before..self.primary.oldest_row_id().0);
    }
}

impl Terminal {
    /// The most pins one terminal holds.
    pub const MAX_PINS: usize = 512;

    /// Pins the position `(row, col)` of the primary screen (`col` is
    /// clamped to the last column). `None` when the row is not stored or
    /// the table is full.
    pub fn pin(&mut self, row: RowId, col: u16) -> Option<Pin> {
        let grid = &self.state.primary;
        grid.row_by_id(row)?;
        let col = col.min(grid.size().cols.saturating_sub(1));
        self.state.pins.add(row.0, col)
    }

    /// Where a pin is now, as a row id of the current geometry epoch and a
    /// column. `None` for an unknown pin and for one whose row is gone.
    #[must_use]
    pub fn pin_position(&self, pin: Pin) -> Option<(RowId, u16)> {
        self.state.pins.look(&self.state.primary, pin)?.ok()
    }

    /// Why a pin has no position. `None` for an unknown pin and for one
    /// that still has a position.
    #[must_use]
    pub fn pin_loss(&self, pin: Pin) -> Option<PinLoss> {
        self.state.pins.look(&self.state.primary, pin)?.err()
    }

    /// Releases a pin; its place can be given out again. An unknown pin is
    /// ignored.
    pub fn unpin(&mut self, pin: Pin) {
        self.state.pins.remove(pin);
    }

    /// Pins held now, live or not: every pin given and not yet released.
    #[must_use]
    pub fn pins_in_use(&self) -> usize {
        usize::from(self.state.pins.used)
    }
}
