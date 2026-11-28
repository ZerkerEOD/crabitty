//! The stored-output reader behind the query engine's seam
//! ([`OutputSource`]): pages of a command's output events, read from the
//! output folders of this data folder (plugins spec 32.1).
//!
//! - Positions are indexes into the frame's event list: `from` 0 is the
//!   start, a page's `next` is where the following page starts, `total` is
//!   the number of events.
//! - Every page comes from a whole read of its frame
//!   ([`frames::read_frame`]: bounds, the file's chain id, the record's
//!   hash), so nothing unverified is ever given out. Decoded frames are
//!   kept in a small cache ([`CACHE_FRAMES`], [`CACHE_BYTES`]); a larger
//!   frame is read again for each page.
//! - The key is the one the recorder writes with, or the one the keyring
//!   holds; once known in a run it is not forgotten, so output sealed
//!   before encryption was switched off stays readable.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::folder;
use crate::frames::{self, FrameRef, ReadError};
use crate::okey::OutputKey;
use crate::outstore;
use crate::query::{OutErr, OutEvent, OutLoc, OutPage, OutputSource};
use crate::store::DirStore;

/// Decoded frames kept at most.
pub const CACHE_FRAMES: usize = 4;
/// Bytes of event data kept decoded at most.
pub const CACHE_BYTES: usize = 16 << 20;

#[derive(Default)]
struct Inner {
    key: Option<OutputKey>,
    /// (chain, file, offset, frame id) and its events, newest use last.
    cache: VecDeque<(String, Vec<OutEvent>, usize)>,
}

/// Reads stored output of the chains of one data folder.
pub struct OutReader {
    data: PathBuf,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for OutReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutReader")
            .field("data", &self.data)
            .finish_non_exhaustive()
    }
}

fn convert(e: frames::OutEvent) -> OutEvent {
    match e {
        frames::OutEvent::Data { ms, bytes } => OutEvent::Data { ms, bytes },
        frames::OutEvent::Cut { skipped, sgr } => OutEvent::Cut { skipped, sgr },
        frames::OutEvent::Fullscreen { ms, bytes } => OutEvent::Fullscreen { ms, bytes },
        frames::OutEvent::Resize { cols, rows } => OutEvent::Resize { cols, rows },
        frames::OutEvent::Lost { bytes } => OutEvent::Lost { bytes },
        frames::OutEvent::End { exit } => OutEvent::End { exit },
    }
}

/// Stored events in the query engine's shape.
pub fn events_of(ev: Vec<frames::OutEvent>) -> Vec<OutEvent> {
    ev.into_iter().map(convert).collect()
}

fn data_len(ev: &[OutEvent]) -> usize {
    ev.iter()
        .map(|e| match e {
            OutEvent::Data { bytes, .. } => bytes.len(),
            _ => 0,
        })
        .sum()
}

impl OutReader {
    /// Over the data folder `data`.
    pub fn new(data: impl Into<PathBuf>) -> Self {
        Self {
            data: data.into(),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A key to open sealed frames with. `None` changes nothing: a key
    /// known once stays for the run.
    pub fn set_key(&self, key: Option<&OutputKey>) {
        if let Some(k) = key {
            self.lock().key = Some(k.clone());
        }
    }

    /// Whether a key is known.
    pub fn has_key(&self) -> bool {
        self.lock().key.is_some()
    }

    /// When the file the record names was removed: the `output-retention`
    /// record of its own chain, else (a secondary's folder trimmed after
    /// it ended) of the primary chain.
    fn removed_at(&self, chain: &str, file: &str) -> Option<u64> {
        let own = DirStore::open_existing(&self.data.join(chain)).ok()?;
        if let Ok(Some(at)) = outstore::removed_on(&own, None, file) {
            return Some(at);
        }
        let run = chain.strip_prefix("log2@")?;
        let primary = DirStore::open_existing(&self.data.join(folder::V2_CHAIN)).ok()?;
        let name = format!("{}@{run}", outstore::OUT);
        outstore::removed_on(&primary, Some(&name), file)
            .ok()
            .flatten()
    }

    /// Every event of the frame `loc` names, read whole and checked.
    fn frame(&self, loc: &OutLoc) -> Result<Vec<OutEvent>, OutErr> {
        if loc.state != "stored" {
            return Err(OutErr::NoneStored(loc.state.clone()));
        }
        let damaged = || OutErr::Damaged("the record does not name its output".into());
        if !folder::is_chain_name(&loc.chain) {
            return Err(damaged());
        }
        let f = FrameRef {
            file: loc.file.clone().ok_or_else(damaged)?,
            offset: loc.offset.ok_or_else(damaged)?,
            stored: loc.stored.ok_or_else(damaged)?,
            frame: loc.frame.clone().ok_or_else(damaged)?,
            hash: loc.hash.clone().ok_or_else(damaged)?,
        };
        let id = format!("{}|{}|{}|{}", loc.chain, f.file, f.offset, f.frame);
        {
            let mut g = self.lock();
            if let Some(i) = g.cache.iter().position(|(k, _, _)| *k == id) {
                let hit = g.cache.remove(i).expect("cached");
                let ev = hit.1.clone();
                g.cache.push_back(hit);
                return Ok(ev);
            }
        }
        let dir = self.data.join(outstore::folder_for(&loc.chain));
        let files = match DirStore::open_existing(&dir) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(OutErr::Removed(self.removed_at(&loc.chain, &f.file)));
            }
            Err(e) => return Err(OutErr::Damaged(e.to_string())),
        };
        let key = self.lock().key.clone();
        let ev = match frames::read_frame(&files, &f, key.as_ref()) {
            Ok(ev) => events_of(ev),
            Err(ReadError::Removed { at }) => {
                return Err(OutErr::Removed(
                    at.or_else(|| self.removed_at(&loc.chain, &f.file)),
                ));
            }
            Err(ReadError::NoKey) => return Err(OutErr::KeyMissing),
            Err(ReadError::Damaged(w)) => return Err(OutErr::Damaged(w)),
            Err(ReadError::Io(w)) => return Err(OutErr::Damaged(w)),
        };
        let size = data_len(&ev);
        if size <= CACHE_BYTES {
            let mut g = self.lock();
            g.cache.push_back((id, ev.clone(), size));
            while g.cache.len() > CACHE_FRAMES
                || g.cache.iter().map(|c| c.2).sum::<usize>() > CACHE_BYTES
            {
                g.cache.pop_front();
            }
        }
        Ok(ev)
    }
}

impl OutputSource for OutReader {
    fn events(&self, out: &OutLoc, from: u64, budget: usize) -> Result<OutPage, OutErr> {
        let all = self.frame(out)?;
        let total = all.len() as u64;
        let start = usize::try_from(from).unwrap_or(usize::MAX).min(all.len());
        let mut events = Vec::new();
        let mut data = 0usize;
        let mut i = start;
        while i < all.len() {
            if !events.is_empty() && data >= budget {
                break;
            }
            if let OutEvent::Data { bytes, .. } = &all[i] {
                data += bytes.len();
            }
            events.push(all[i].clone());
            i += 1;
        }
        Ok(OutPage {
            events,
            next: (i < all.len()).then_some(i as u64),
            total,
        })
    }
}
