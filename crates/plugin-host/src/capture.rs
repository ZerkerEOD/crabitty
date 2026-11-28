//! The capture pump (API 1.3 `capture.set-capture` and the bytes of
//! `capture-guest`; `docs/specs/plugins.md` section 26.5).
//!
//! On the host thread. While any current instance that holds
//! `terminal.capture` asked for capture, the pump owns a
//! [`CaptureHub`], attaches every pane of the host to it
//! ([`PaneAccess::capture_output`]), and is the only writer of capture
//! events into instances' queues: the command events of section 24
//! (`begin`, `elevated`, `end`, from the command log) and the bytes the
//! panes kept ([`PaneCapture::take`]) are merged per pane, in order:
//! `begin`, then the bytes of the command, then `end` with its byte
//! count. An `end` waits for its bytes at most [`WAIT`]; what is still
//! kept then becomes a `lost`.
//!
//! Bytes move into the queues only while every instance that gets them has
//! room, so a slow plugin makes the pane's capture cut (head and tail), it
//! never blocks a pane and never makes the queue drop an event.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crabitty_core::capture::{Budget, CaptureHub, CaptureOptions, PaneCapture, WAIT};
use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{CaptureEvent as Core, CaptureSink, PaneAccess};
use crabitty_plugin_rpc::capture as rc;

use crate::env::{PluginShared, lock};
use crate::hostloop::HostMsg;

/// How often the pump runs while capture is on (and when a pane says it
/// has bytes, sooner).
pub const TICK: Duration = Duration::from_millis(50);
/// How often the pump looks for panes opened since.
pub const PANE_SYNC: Duration = Duration::from_millis(500);
/// Most command events held for one pane; beyond, the oldest goes at
/// once.
pub const MAX_HELD: usize = 4096;
/// Most bytes taken from a pane in one hold of its lock.
pub const TAKE_SLICE: usize = 64 * 1024;
/// Most commands remembered as begun, and byte counts of finished
/// segments waiting for their `end`.
pub const MAX_REMEMBERED: usize = 4096;

/// Tells the host thread, once until the pump runs, that a pane has bytes.
#[derive(Debug)]
pub struct Ready {
    flag: AtomicBool,
    tx: Sender<HostMsg>,
}

impl CaptureSink for Ready {
    fn ready(&self) {
        if !self.flag.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(HostMsg::CaptureReady);
        }
    }
}

/// An instance the pump may deliver to.
#[derive(Clone)]
pub struct Target {
    /// The instance (its slot's current one).
    pub shared: Arc<PluginShared>,
    /// It holds `terminal.capture` and asked for capture: it gets bytes.
    pub bytes: bool,
    /// It holds `terminal.commands`: it gets `begin`, `elevated`, `end`
    /// of the panes its subscription wants (section 24.4).
    pub commands: bool,
}

impl Target {
    fn live(&self) -> bool {
        !self.shared.ext.no_capture_export.load(Ordering::Acquire)
    }

    fn wants_command(&self, pane: u64) -> bool {
        let cmd =
            crate::events::bit(crate::bindings::plugin::crabitty::plugin::events::Kinds::COMMANDS);
        self.commands && self.live() && lock(&self.shared.subscription).wants(cmd, Some(pane))
    }

    fn room(&self) -> (usize, usize) {
        lock(&self.shared.ext.capture).room()
    }
}

/// A command event waiting for its turn.
#[derive(Debug)]
struct Held {
    capture: u64,
    event: rc::CaptureEvent,
    since: Instant,
    /// `end`: the pane's capture was told the command ended.
    finished: bool,
}

/// The pump's state.
pub struct Pump {
    /// Who asked: plugin → (generation, options).
    askers: BTreeMap<String, (u64, CaptureOptions)>,
    hub: Option<Arc<CaptureHub>>,
    ready: Option<Arc<Ready>>,
    panes: HashMap<u64, Arc<PaneCapture>>,
    held: BTreeMap<u64, VecDeque<Held>>,
    begun: HashSet<u64>,
    begun_order: VecDeque<u64>,
    /// Byte counts of commands whose output was all given, until their
    /// `end` comes.
    totals: HashMap<u64, u64>,
    totals_order: VecDeque<u64>,
    next_tick: Instant,
    next_sync: Instant,
}

impl Default for Pump {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Pump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pump")
            .field("askers", &self.askers.len())
            .field("panes", &self.panes.len())
            .finish_non_exhaustive()
    }
}

impl Pump {
    /// Off, nobody asked.
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            askers: BTreeMap::new(),
            hub: None,
            ready: None,
            panes: HashMap::new(),
            held: BTreeMap::new(),
            begun: HashSet::new(),
            begun_order: VecDeque::new(),
            totals: HashMap::new(),
            totals_order: VecDeque::new(),
            next_tick: now,
            next_sync: now,
        }
    }

    /// Whether some instance asked for capture (the host then keeps the
    /// command log attached).
    pub fn is_on(&self) -> bool {
        !self.askers.is_empty()
    }

    /// `plugin`'s instance `generation` asked for capture (`on`) with
    /// `options`, or withdrew its ask.
    pub fn ask(&mut self, plugin: &str, generation: u64, on: bool, options: CaptureOptions) {
        if on {
            self.askers
                .insert(plugin.to_owned(), (generation, options.clamped()));
        } else {
            self.askers.remove(plugin);
        }
        self.next_tick = Instant::now();
    }

    /// `plugin`'s instance stopped: it no longer counts.
    pub fn forget(&mut self, plugin: &str) {
        if self.askers.remove(plugin).is_some() {
            self.next_tick = Instant::now();
        }
    }

    /// Whether `plugin`'s instance `generation` asked.
    pub fn asked(&self, plugin: &str, generation: u64) -> bool {
        self.askers.get(plugin).is_some_and(|a| a.0 == generation)
    }

    /// When the host thread must run the pump next.
    pub fn wake(&self) -> Option<Instant> {
        (self.is_on() || self.hub.is_some() || !self.held.is_empty()).then_some(self.next_tick)
    }

    /// The options in force: the largest head and tail, `keep` and
    /// `unmarked` if anyone asked for them.
    pub fn options(&self) -> Option<CaptureOptions> {
        let mut it = self.askers.values().map(|a| a.1);
        let first = it.next()?;
        Some(it.fold(first, |a, b| CaptureOptions {
            head_bytes: a.head_bytes.max(b.head_bytes),
            tail_bytes: a.tail_bytes.max(b.tail_bytes),
            keep_fullscreen: a.keep_fullscreen || b.keep_fullscreen,
            unmarked: a.unmarked || b.unmarked,
        }))
    }

    /// A command event of `pane` from the command log, while capture is
    /// on: it waits for its turn.
    pub fn hold(&mut self, pane: u64, event: rc::CaptureEvent) {
        let capture = match &event {
            rc::CaptureEvent::Begin(b) => b.capture,
            rc::CaptureEvent::End(e) => e.capture,
            rc::CaptureEvent::Elevated(e) => e.capture,
            _ => 0,
        };
        let q = self.held.entry(pane).or_default();
        q.push_back(Held {
            capture,
            event,
            since: Instant::now(),
            finished: false,
        });
        self.next_tick = Instant::now();
    }

    /// One pass: who counts, the hub, the panes, then every pane's
    /// events in order. `current(plugin, generation)` says whether an
    /// asker is still its slot's current instance and holds
    /// `terminal.capture`; `next_id` makes slice ids; `run` is the run id
    /// told in `slice`.
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &mut self,
        now: Instant,
        panes: &dyn PaneAccess,
        tx: &Sender<HostMsg>,
        targets: &[Target],
        current: &dyn Fn(&str, u64) -> bool,
        next_id: &mut dyn FnMut() -> u64,
        run: &str,
    ) {
        self.next_tick = now + TICK;
        self.askers.retain(|p, a| current(p, a.0));
        let Some(options) = self.options() else {
            self.stop(panes, targets);
            return;
        };
        let hub = match &self.hub {
            Some(h) => {
                h.set_options(options);
                h.clone()
            }
            None => {
                let ready = Arc::new(Ready {
                    flag: AtomicBool::new(false),
                    tx: tx.clone(),
                });
                let h = CaptureHub::new(options, ready.clone());
                self.ready = Some(ready);
                self.hub = Some(h.clone());
                self.next_sync = now;
                h
            }
        };
        if let Some(r) = &self.ready {
            r.flag.store(false, Ordering::Release);
        }
        if now >= self.next_sync {
            self.next_sync = now + PANE_SYNC;
            self.sync_panes(panes, &hub);
        }
        let list: Vec<u64> = self
            .held
            .keys()
            .chain(self.panes.keys())
            .copied()
            .collect::<std::collections::BTreeSet<u64>>()
            .into_iter()
            .collect();
        for pane in list {
            self.pane(pane, now, targets, next_id, run);
        }
        self.held.retain(|_, q| !q.is_empty());
        for t in targets {
            if !lock(&t.shared.ext.capture).is_empty() {
                t.shared.nudge();
            }
        }
    }

    /// Attaches panes opened since; forgets panes that are gone and have
    /// nothing left.
    fn sync_panes(&mut self, panes: &dyn PaneAccess, hub: &Arc<CaptureHub>) {
        let list = panes.panes();
        for p in &list {
            if !self.panes.contains_key(&p.pane.0)
                && let Some(c) = panes.capture_output(p.pane, Some(hub))
            {
                self.panes.insert(p.pane.0, c);
            }
        }
        self.panes
            .retain(|id, c| list.iter().any(|p| p.pane.0 == *id) || !(c.ended() && c.idle()));
    }

    /// Capture is off: panes stop, held events go as they would without
    /// capture.
    fn stop(&mut self, panes: &dyn PaneAccess, targets: &[Target]) {
        if self.hub.take().is_some() {
            for id in self.panes.keys() {
                panes.capture_output(PaneId(*id), None);
            }
        }
        self.ready = None;
        self.panes.clear();
        for (pane, q) in std::mem::take(&mut self.held) {
            for h in q {
                for t in targets.iter().filter(|t| t.wants_command(pane)) {
                    t.shared.ext.push_capture(h.event.clone());
                }
            }
        }
        for t in targets {
            t.shared.nudge();
        }
        self.begun.clear();
        self.totals.clear();
        self.totals_order.clear();
        self.begun_order.clear();
    }

    fn remember_begun(&mut self, capture: u64) {
        if self.begun.insert(capture) {
            self.begun_order.push_back(capture);
            if self.begun_order.len() > MAX_REMEMBERED
                && let Some(old) = self.begun_order.pop_front()
            {
                self.begun.remove(&old);
            }
        }
    }

    /// Whether every recipient of `e` has room for it.
    fn room_for(recipients: &[&Target], e: &rc::CaptureEvent) -> bool {
        let size = crate::guest_ext::capture_size(e);
        recipients.iter().all(|t| {
            let (n, b) = t.room();
            n >= 1 && b >= size
        })
    }

    fn give(recipients: &[&Target], e: &rc::CaptureEvent) {
        for t in recipients {
            t.shared.ext.push_capture(e.clone());
        }
    }

    /// One pane: its bytes and its held command events, in order.
    fn pane(
        &mut self,
        pane: u64,
        now: Instant,
        targets: &[Target],
        next_id: &mut dyn FnMut() -> u64,
        run: &str,
    ) {
        let bytes_to: Vec<&Target> = targets.iter().filter(|t| t.bytes && t.live()).collect();
        let cmd_to: Vec<&Target> = targets.iter().filter(|t| t.wants_command(pane)).collect();
        let pc = self.panes.get(&pane).cloned();
        if let Some(pc) = &pc {
            pc.tick(now);
        }
        // Every round either gives something or stops.
        for _ in 0..(MAX_HELD + 64) {
            if let Some(pc) = &pc {
                self.bytes(pc, &bytes_to, next_id, run);
            }
            let Some(q) = self.held.get_mut(&pane) else {
                return;
            };
            let Some(h) = q.front_mut() else {
                return;
            };
            let capture = h.capture;
            let late = now.saturating_duration_since(h.since) >= WAIT;
            let mut lost = None;
            let mut begin = false;
            match &mut h.event {
                rc::CaptureEvent::Begin(_) => {
                    // The output before this command goes first.
                    if pc.as_ref().is_some_and(|c| c.ahead_of(capture)) && !late {
                        return;
                    }
                    begin = true;
                }
                rc::CaptureEvent::End(end) => {
                    if !h.finished {
                        h.finished = true;
                        if let Some(c) = &pc {
                            c.finish(capture);
                        }
                    }
                    let total = self
                        .totals
                        .remove(&capture)
                        .or_else(|| pc.as_ref().and_then(|c| c.take_total(capture)));
                    match total {
                        Some(t) => end.total_bytes = t,
                        None if !pc.as_ref().is_some_and(|c| c.has(capture)) => end.total_bytes = 0,
                        None if late => {
                            if let Some((l, t)) = pc.as_ref().and_then(|c| c.give_up(capture)) {
                                end.total_bytes = t;
                                lost = (l > 0).then_some(l);
                            }
                        }
                        // Its bytes are still coming.
                        None => return,
                    }
                }
                _ => {}
            }
            if !Self::room_for(&cmd_to, &h.event) && !late && lost.is_none() {
                return;
            }
            let Some(h) = q.pop_front() else {
                return;
            };
            if let Some(bytes) = lost {
                let e = rc::CaptureEvent::Lost(rc::LostOutput {
                    pane,
                    capture: Some(capture),
                    bytes,
                });
                Self::give(&bytes_to, &e);
            }
            Self::give(&cmd_to, &h.event);
            if begin {
                self.remember_begun(capture);
            } else if matches!(h.event, rc::CaptureEvent::End(_)) {
                self.begun.remove(&capture);
            }
        }
    }

    /// The bytes a pane's capture has ready, as far as every recipient has
    /// room.
    fn bytes(
        &mut self,
        pc: &Arc<PaneCapture>,
        to: &[&Target],
        next_id: &mut dyn FnMut() -> u64,
        run: &str,
    ) {
        // Room for this round: the smallest of the recipients', a few
        // events kept free for command events.
        let mut budget = Budget {
            bytes: usize::MAX,
            events: crabitty_core::capture::MAX_WAITING,
        };
        for t in to {
            let (n, b) = t.room();
            budget.events = budget.events.min(n.saturating_sub(8));
            budget.bytes = budget.bytes.min(b.saturating_sub(4096));
        }
        if budget.events == 0 {
            return;
        }
        // At most one `data` event's worth a lock hold, so the pane's reader thread never
        // waits long for the pump.
        let mut taken = crabitty_core::capture::Taken::default();
        loop {
            let mut slice = Budget {
                bytes: budget.bytes.min(TAKE_SLICE),
                events: budget.events,
            };
            let before = slice;
            let begun = &self.begun;
            let t = pc.take(&mut slice, &|c| begun.contains(&c), next_id);
            budget.bytes -= before.bytes - slice.bytes;
            budget.events -= before.events - slice.events;
            let progress = !t.events.is_empty() || !t.finished.is_empty();
            taken.events.extend(t.events);
            taken.finished.extend(t.finished);
            if !progress || budget.events == 0 || budget.bytes == 0 {
                break;
            }
        }
        for e in &taken.events {
            if let Some((_, e)) = event_of(e, run) {
                Self::give(to, &e);
            }
        }
        for (capture, total) in taken.finished {
            self.totals.insert(capture, total);
            self.totals_order.push_back(capture);
            if self.totals_order.len() > MAX_REMEMBERED
                && let Some(old) = self.totals_order.pop_front()
            {
                self.totals.remove(&old);
            }
        }
    }
}

/// A byte event of a pane's capture on the wire of `capture-guest` (the
/// command events are `remote_loop::capture_of`'s).
pub(crate) fn event_of(e: &Core, run: &str) -> Option<(u64, rc::CaptureEvent)> {
    Some(match e {
        Core::Data {
            capture,
            pane,
            ms,
            bytes,
        } => (
            pane.0,
            rc::CaptureEvent::Data(rc::OutputData {
                capture: *capture,
                pane: pane.0,
                ms: *ms,
                bytes: bytes.clone(),
            }),
        ),
        Core::Cut {
            capture,
            pane,
            skipped,
            sgr,
        } => (
            pane.0,
            rc::CaptureEvent::Cut(rc::OutputCut {
                capture: *capture,
                pane: pane.0,
                skipped: *skipped,
                sgr: sgr.clone(),
            }),
        ),
        Core::Fullscreen {
            capture,
            pane,
            ms,
            bytes,
        } => (
            pane.0,
            rc::CaptureEvent::Fullscreen(rc::FullscreenSpan {
                capture: *capture,
                pane: pane.0,
                ms: *ms,
                bytes: *bytes,
            }),
        ),
        Core::Resize {
            capture,
            pane,
            cols,
            rows,
        } => (
            pane.0,
            rc::CaptureEvent::Resize(rc::PaneResize {
                capture: *capture,
                pane: pane.0,
                cols: *cols,
                rows: *rows,
            }),
        ),
        Core::Slice {
            capture,
            pane,
            started,
            cols,
            rows,
        } => (
            pane.0,
            rc::CaptureEvent::Slice(rc::SliceBegin {
                capture: *capture,
                pane: pane.0,
                run: run.to_owned(),
                started: ms(*started),
                cols: *cols,
                rows: *rows,
            }),
        ),
        Core::SliceEnd {
            capture,
            pane,
            finished,
            total,
        } => (
            pane.0,
            rc::CaptureEvent::SliceEnd(rc::SliceFinish {
                capture: *capture,
                pane: pane.0,
                finished: ms(*finished),
                total_bytes: *total,
            }),
        ),
        Core::Lost {
            pane,
            capture,
            bytes,
        } => (
            pane.0,
            rc::CaptureEvent::Lost(rc::LostOutput {
                pane: pane.0,
                capture: *capture,
                bytes: *bytes,
            }),
        ),
        Core::Begin(_) | Core::Elevated(_) | Core::End(_) => return None,
    })
}

fn ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
