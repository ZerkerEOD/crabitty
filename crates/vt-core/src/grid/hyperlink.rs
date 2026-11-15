//! OSC 8 hyperlinks ("Hyperlinks (a.k.a. HTML-like anchors) in terminal
//! emulators", Egmont Koblinger's specification, gist.github.com/egmontkob).
//!
//! Links are interned per terminal and shared by both screens. Two OSC 8
//! openings with the same explicit `id=` and the same URI are the same link
//! (the specification's rule for hover highlighting across rows); an opening
//! without `id=` is always a new link.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use super::Grid;

/// Identifier of an interned hyperlink. Never 0, so `Option<HyperlinkId>` is
/// 4 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HyperlinkId(NonZeroU32);

impl HyperlinkId {
    /// Builds an id; `None` for 0.
    pub const fn new(v: u32) -> Option<Self> {
        match NonZeroU32::new(v) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    /// The raw value.
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// An accepted hyperlink.
///
/// Acceptance rules (spec 7, "sanitise OSC 8 link schemes"): the URI is at
/// most [`Limits::hyperlink_uri_max_bytes`](crate::config::Limits::hyperlink_uri_max_bytes),
/// every byte is in 0x21..=0x7E (the OSC 8 specification requires
/// percent-encoding of anything else), and its scheme (RFC 3986 section 3.1,
/// compared case-insensitively) is in
/// [`Config::hyperlink_schemes`](crate::config::Config::hyperlink_schemes).
/// Anything else is rejected and the text prints without a link.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hyperlink {
    id: Option<String>,
    uri: String,
}

impl Hyperlink {
    /// Builds a link without checks (for snapshot restore; the restorer
    /// re-applies the acceptance rules).
    pub fn new(id: Option<String>, uri: String) -> Self {
        Self { id, uri }
    }

    /// The explicit `id=` parameter, if any.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The URI exactly as received.
    pub fn uri(&self) -> &str {
        &self.uri
    }

    fn heap_bytes(&self) -> usize {
        self.uri.capacity() + self.id.as_ref().map_or(0, String::capacity)
    }
}

/// The interned hyperlinks of one terminal, shared by both grids.
///
/// Ids are slot indices plus one, so lookup is O(1) and an id stays valid as
/// long as any cell, the pen or a saved cursor can refer to it. Liveness is
/// decided by mark-and-sweep over both grids (the same scheme as the style
/// table): when the table holds `max` links, interning first sweeps every
/// link no row and no caller-named root refers to; if the table is still
/// full the new link is rejected (spec 7: "sweep, then reject"). Freed ids
/// are recycled lowest first. A sweep that frees nothing suppresses further
/// sweeps for `max / 16` intern attempts, so a hostile stream cannot force a
/// full scrollback scan per OSC 8.
///
/// The lookup map is a `BTreeMap` (deterministic, spec 8). Only links with
/// an explicit `id=` are entered: a link without one is never shared.
#[derive(Clone, Debug, Default)]
pub struct HyperlinkTable {
    slots: Vec<Option<Hyperlink>>,
    free: Vec<u32>,
    by_key: BTreeMap<(String, String), HyperlinkId>,
    live: usize,
    /// Intern attempts left before another sweep is allowed.
    sweep_backoff: u32,
}

impl HyperlinkTable {
    /// The link for `id`.
    pub fn get(&self, id: HyperlinkId) -> Option<&Hyperlink> {
        self.slots
            .get(usize::try_from(id.get()).ok()?.checked_sub(1)?)?
            .as_ref()
    }

    /// Number of live links.
    pub fn len(&self) -> usize {
        self.live
    }

    /// No live link.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Approximate heap bytes.
    pub fn memory_bytes(&self) -> u64 {
        let slots = self.slots.capacity() * std::mem::size_of::<Option<Hyperlink>>()
            + self
                .slots
                .iter()
                .flatten()
                .map(Hyperlink::heap_bytes)
                .sum::<usize>();
        // The map duplicates the key strings; count them and a node share.
        let map: usize = self
            .by_key
            .keys()
            .map(|(a, b)| a.len() + b.len() + 64)
            .sum();
        (slots + map + self.free.capacity() * 4) as u64
    }

    /// Interns `link`. A link with the same explicit id and URI as a live one
    /// returns that one's id. When `max` links are live, unreferenced links
    /// are swept first (`grids` are scanned; `roots` are ids held outside the
    /// grids, such as the pen's and the saved cursors'). Returns `None` when
    /// the table is still full: the caller prints without a link.
    #[allow(dead_code)] // Called by the OSC 8 handler (WP-osc).
    pub(crate) fn intern(
        &mut self,
        link: Hyperlink,
        max: u32,
        grids: &[&Grid],
        roots: &[HyperlinkId],
    ) -> Option<HyperlinkId> {
        if let Some(id) = &link.id
            && let Some(found) = self.by_key.get(&(id.clone(), link.uri.clone()))
        {
            return Some(*found);
        }
        let max = max as usize;
        if self.live >= max {
            if self.sweep_backoff > 0 {
                self.sweep_backoff -= 1;
                return None;
            }
            let before = self.live;
            self.sweep(grids, roots);
            if self.live >= max {
                if self.live == before {
                    self.sweep_backoff = u32::try_from(max / 16).unwrap_or(u32::MAX);
                }
                return None;
            }
        }
        let index = match self.free.pop() {
            Some(i) => i as usize,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        };
        let id = HyperlinkId::new(u32::try_from(index + 1).ok()?)?;
        if let Some(key) = &link.id {
            self.by_key.insert((key.clone(), link.uri.clone()), id);
        }
        if let Some(slot) = self.slots.get_mut(index) {
            *slot = Some(link);
        }
        self.live += 1;
        Some(id)
    }

    /// Frees every link that no row of `grids` and no id in `roots` refers to.
    #[allow(dead_code)] // Called by the OSC 8 handler (WP-osc).
    pub(crate) fn sweep(&mut self, grids: &[&Grid], roots: &[HyperlinkId]) {
        let mut marked = vec![false; self.slots.len()];
        let mut mark = |id: HyperlinkId| {
            if let Some(m) = (id.get() as usize)
                .checked_sub(1)
                .and_then(|i| marked.get_mut(i))
            {
                *m = true;
            }
        };
        for g in grids {
            g.for_each_row(|row| {
                for s in row.hyperlink_spans() {
                    mark(s.link);
                }
            });
        }
        for id in roots {
            mark(*id);
        }
        self.live = 0;
        for (slot, keep) in self.slots.iter_mut().zip(&marked) {
            if !keep {
                *slot = None;
            } else if slot.is_some() {
                self.live += 1;
            }
        }
        while self.slots.last().is_some_and(Option::is_none) {
            self.slots.pop();
        }
        self.free = (0..self.slots.len())
            .rev()
            .filter(|&i| self.slots[i].is_none())
            .map(|i| i as u32)
            .collect();
        let slots = &self.slots;
        self.by_key.retain(|_, id| {
            slots
                .get(id.get() as usize - 1)
                .is_some_and(Option::is_some)
        });
    }
}
