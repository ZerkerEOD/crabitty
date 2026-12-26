//! The order in which repositories are read: what is on the screen first,
//! then what was never read, then what waited longest. The clock is given
//! in, in milliseconds that only go forward.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// How often things are read again, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pace {
    /// Rows on the screen.
    pub visible: u64,
    /// The other rows.
    pub rest: u64,
    /// The look at the time stamps of the rows on the screen.
    pub stamps: u64,
    /// The question to the agents plugin.
    pub agents: u64,
    /// How long a row must stay chosen before its details are read.
    pub settle: u64,
    /// Between two writes of the kept answers.
    pub save: u64,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            visible: 60_000,
            rest: 600_000,
            stamps: 5_000,
            agents: 30_000,
            settle: 200,
            save: 30_000,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Item {
    /// When the last read ended.
    done: Option<u64>,
    running: bool,
    visible: bool,
    /// Read at the next turn whatever the clock says.
    urgent: bool,
    /// Read only when asked for.
    held: bool,
    /// Its place in the list, which settles ties.
    place: usize,
}

/// The repositories waiting to be read, by [`super::Found::id`].
#[derive(Clone, Debug, Default)]
pub struct Queue {
    items: HashMap<PathBuf, Item>,
}

impl Queue {
    /// The repositories there are now, in the order of the rows. What was
    /// read keeps its time.
    pub fn set<'a>(&mut self, ids: impl Iterator<Item = &'a PathBuf>) {
        let mut old = std::mem::take(&mut self.items);
        for (place, id) in ids.enumerate() {
            let mut item = old.remove(id).unwrap_or_default();
            item.place = place;
            self.items.insert(id.clone(), item);
        }
    }

    /// The repositories on the screen now.
    pub fn set_visible(&mut self, on_screen: impl Fn(&Path) -> bool) {
        for (id, i) in &mut self.items {
            i.visible = on_screen(id);
        }
    }

    /// Those on the screen that are not being read.
    #[must_use]
    pub fn visible(&self) -> Vec<PathBuf> {
        let mut v: Vec<(&PathBuf, usize)> = self
            .items
            .iter()
            .filter(|(_, i)| i.visible && !i.running && !i.held)
            .map(|(id, i)| (id, i.place))
            .collect();
        v.sort_by_key(|(_, p)| *p);
        v.into_iter().map(|(id, _)| id.clone()).collect()
    }

    /// Reads `id` at the next turn, also when it is held.
    pub fn urge(&mut self, id: &Path) {
        if let Some(i) = self.items.get_mut(id) {
            i.urgent = true;
        }
    }

    /// Reads everything at the next turn.
    pub fn urge_all(&mut self) {
        for i in self.items.values_mut() {
            i.urgent = true;
            i.held = false;
        }
    }

    /// Whether `id` is left alone by the clock.
    pub fn hold(&mut self, id: &Path, held: bool) {
        if let Some(i) = self.items.get_mut(id) {
            i.held = held;
        }
    }

    /// The next one to read, marked as running.
    pub fn take(&mut self, now: u64, pace: &Pace) -> Option<PathBuf> {
        let id = self
            .items
            .iter()
            .filter(|(_, i)| !i.running && i.due(pace).is_some_and(|t| t <= now))
            .min_by_key(|(_, i)| (!i.visible, !i.urgent, i.done, i.place))
            .map(|(id, _)| id.clone())?;
        if let Some(i) = self.items.get_mut(&id) {
            i.running = true;
            i.urgent = false;
        }
        Some(id)
    }

    /// Its read ended.
    pub fn done(&mut self, id: &Path, now: u64) {
        if let Some(i) = self.items.get_mut(id) {
            i.running = false;
            i.done = Some(now);
        }
    }

    /// Its read was ended in the middle: it is due again.
    pub fn again(&mut self, id: &Path) {
        if let Some(i) = self.items.get_mut(id) {
            i.running = false;
            i.urgent = true;
        }
    }

    /// When the next one is due; `None` when none ever is.
    #[must_use]
    pub fn next_at(&self, pace: &Pace) -> Option<u64> {
        self.items
            .values()
            .filter(|i| !i.running)
            .filter_map(|i| i.due(pace))
            .min()
    }
}

impl Item {
    fn due(&self, pace: &Pace) -> Option<u64> {
        if self.urgent {
            return Some(0);
        }
        if self.held {
            return None;
        }
        let every = if self.visible {
            pace.visible
        } else {
            pace.rest
        };
        Some(self.done.map_or(0, |d| d.saturating_add(every)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: usize) -> PathBuf {
        PathBuf::from(format!("r{n}"))
    }

    fn queue(n: usize) -> Queue {
        let ids: Vec<PathBuf> = (0..n).map(id).collect();
        let mut q = Queue::default();
        q.set(ids.iter());
        q
    }

    // Broken, the rows the person looks at would wait behind hundreds of
    // others, or one repository would be read twice at once.
    #[test]
    fn what_is_on_the_screen_comes_first() {
        let p = Pace::default();
        let mut q = queue(4);
        q.set_visible(|i| i == id(2) || i == id(3));
        let order: Vec<PathBuf> = std::iter::from_fn(|| q.take(0, &p)).collect();
        assert_eq!(order, [id(2), id(3), id(0), id(1)]);
        assert_eq!(q.next_at(&p), None, "all are being read");
    }

    // Broken, rows would never be read again, or be read without pause.
    #[test]
    fn rows_are_read_again_by_the_clock() {
        let p = Pace::default();
        let mut q = queue(2);
        q.set_visible(|i| i == id(0));
        for want in [id(0), id(1)] {
            assert_eq!(q.take(1_000, &p), Some(want.clone()));
            q.done(&want, 1_000);
        }
        assert_eq!(q.take(1_000, &p), None, "each once");
        assert_eq!(q.next_at(&p), Some(61_000));
        assert_eq!(q.take(60_999, &p), None);
        assert_eq!(q.take(61_000, &p), Some(id(0)));
        q.done(&id(0), 61_000);
        assert_eq!(q.take(120_999, &p), None);
        assert_eq!(q.take(601_000, &p), Some(id(0)));
        assert_eq!(q.take(601_000, &p), Some(id(1)));
        assert_eq!(q.take(601_000, &p), None);
    }

    // Broken, a changed repository would wait for the clock, or one read
    // "once" would be read again without being asked.
    #[test]
    fn asked_for_rows_and_held_rows() {
        let p = Pace::default();
        let mut q = queue(2);
        for _ in 0..2 {
            let i = q.take(0, &p).expect("due");
            q.done(&i, 0);
        }
        q.urge(&id(1));
        assert_eq!(q.take(1, &p), Some(id(1)));
        q.done(&id(1), 1);
        assert_eq!(q.take(2, &p), None);
        q.hold(&id(1), true);
        assert_eq!(q.take(10_000_000, &p), Some(id(0)));
        assert_eq!(q.take(10_000_000, &p), None);
        q.urge_all();
        assert_eq!(q.take(10_000_001, &p), Some(id(1)));
        // Rows that are gone are forgotten, the others keep their time.
        q.done(&id(1), 10_000_001);
        q.set([id(1), id(7)].iter());
        assert_eq!(q.take(10_000_002, &p), Some(id(7)));
        assert_eq!(q.take(10_000_002, &p), None);
        q.done(&id(0), 5);
    }
}
