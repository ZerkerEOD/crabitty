//! The layout document (spec 6.4, 5.7). Complete (WP-0): types and
//! [`LayoutDoc::validate`].
//!
//! A session's layout is owned by the daemon and broadcast as a versioned
//! document. It holds only fixed-size facts per pane ([`PaneFacts`]); the
//! variable-size per-pane data (hold text, jobs list) travels in separate
//! `PaneMeta` messages ([`PaneMetaDoc`]) so the document stays under its
//! 1 MiB cap at the hard maxima.
//!
//! A receiver validates every document whole before using it
//! (`core::session_layout::SessionLayout::from_doc` calls
//! [`LayoutDoc::validate`] first) and refuses it whole if invalid.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::ids::{Instance, PaneId, SessionId, TabId};
use crate::intent::{Axis, SizePolicy};
use crate::text::{NAME_MAX, TITLE_MAX, is_clean, is_session_name};
use crate::{Limits, ProtoError};

/// Jobs listed per pane in a `PaneMeta` (as `core::jobs::MAX_JOBS`).
pub const MAX_JOBS: usize = 64;

/// The deepest split tree any decoder builds (spec 6.13). Deeper input is
/// refused while decoding, before [`LayoutDoc::validate`] applies the
/// smaller `Limits::layout_depth`, so decoding, `Clone`, `Drop`, `Hash` and
/// `validate` (all recursive) never run deeper than this on received input.
pub const NODE_DECODE_DEPTH: usize = 256;

/// A node of a tab's split tree (as `core::layout::Node`). `Deserialize` is
/// written by hand to refuse trees deeper than [`NODE_DECODE_DEPTH`] in any
/// serde format; the wire bytes are those of the derived implementation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum Node {
    /// A pane.
    Leaf(PaneId),
    /// Two children sharing the rectangle.
    Split {
        /// How the rectangle is divided.
        axis: Axis,
        /// `f32::to_bits` of the first child's share, which must be finite
        /// and in `(0, 1)` (bits, so the document is `Eq` and hashes).
        ratio_bits: u32,
        /// Left or top.
        first: Box<Node>,
        /// Right or bottom.
        second: Box<Node>,
    },
}

thread_local! {
    /// Nesting of [`Node`] decodes on this thread.
    static NODE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Holds one level of `NODE_DEPTH`; released on every exit, unwinding too.
struct DepthGuard;

impl DepthGuard {
    fn enter() -> Option<Self> {
        NODE_DEPTH.with(|c| {
            let d = c.get() + 1;
            if d > NODE_DECODE_DEPTH {
                return None;
            }
            c.set(d);
            Some(Self)
        })
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        NODE_DEPTH.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Same name, variants and fields as `Node`, so every format sees
        // the derived shape.
        #[derive(Deserialize)]
        #[serde(rename = "Node")]
        enum Repr {
            Leaf(PaneId),
            Split {
                axis: Axis,
                ratio_bits: u32,
                first: Box<Node>,
                second: Box<Node>,
            },
        }
        let Some(_guard) = DepthGuard::enter() else {
            return Err(<D::Error as serde::de::Error>::custom(
                "split tree too deep",
            ));
        };
        Ok(match Repr::deserialize(d)? {
            Repr::Leaf(p) => Self::Leaf(p),
            Repr::Split {
                axis,
                ratio_bits,
                first,
                second,
            } => Self::Split {
                axis,
                ratio_bits,
                first,
                second,
            },
        })
    }
}

impl Node {
    /// The split ratio as `f32`.
    #[must_use]
    pub fn ratio(ratio_bits: u32) -> f32 {
        f32::from_bits(ratio_bits)
    }

    /// Every pane of the tree, first to second.
    #[must_use]
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        let mut stack = vec![self];
        while let Some(n) = stack.pop() {
            match n {
                Self::Leaf(p) => out.push(*p),
                Self::Split { first, second, .. } => {
                    stack.push(second);
                    stack.push(first);
                }
            }
        }
        out
    }
}

/// A tab's progress indicator (OSC 9;4), percentages 0 to 100.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Progress {
    /// No progress shown.
    #[default]
    None,
    /// Normal, at this percentage.
    Normal(u8),
    /// Error, at this percentage.
    Error(u8),
    /// Busy without a percentage.
    Indeterminate,
    /// Paused, at this percentage.
    Paused(u8),
}

/// One tab.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TabDoc {
    /// Id.
    pub id: TabId,
    /// The user's name override (a title, at most 1 KiB).
    pub name: Option<String>,
    /// The split tree.
    pub root: Node,
    /// Focused pane; in `root`.
    pub focused: PaneId,
    /// Zoomed pane; in `root`.
    pub zoomed: Option<PaneId>,
    /// Focus history, most recent last; every entry in `root`.
    pub history: Vec<PaneId>,
    /// A pane of this tab rang the bell since the tab was last active.
    pub bell: bool,
    /// Output arrived since the tab was last active.
    pub activity: bool,
    /// Progress (OSC 9;4) of the focused pane.
    pub progress: Progress,
}

/// A parked task's state (as `core::park::TaskState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskStateDoc {
    /// A command runs.
    Running,
    /// A command finished.
    Done {
        /// Exit status, when the shell sent one.
        exit: Option<i32>,
    },
    /// Parked at a prompt.
    Idle,
    /// The pane's program exited.
    Ended {
        /// Exit code.
        code: Option<i32>,
        /// Terminating signal.
        signal: Option<i32>,
    },
}

/// One tray card. Times are the daemon's wall clock in milliseconds since
/// the Unix epoch; a client computes elapsed time against
/// [`LayoutDoc::daemon_now_ms`], never its own clock (spec 5.7).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrayDoc {
    /// The parked pane.
    pub pane: PaneId,
    /// The tab it was parked from (may no longer exist).
    pub from_tab: TabId,
    /// When it was parked.
    pub parked_ms: u64,
    /// When its running command started, else `parked_ms`.
    pub started_ms: u64,
    /// State.
    pub state: TaskStateDoc,
    /// Rang the bell while parked.
    pub bell: bool,
    /// Printed since the tray was last looked at.
    pub activity: bool,
    /// Finished or ended and not seen yet.
    pub unseen: bool,
    /// Card title (a title, at most 1 KiB).
    pub title: String,
}

/// How a pane's program ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExitDoc {
    /// Exit code.
    pub code: Option<i32>,
    /// Terminating signal (Unix).
    pub signal: Option<i32>,
}

/// Fixed-size facts of one pane (spec 6.4).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneFacts {
    /// Pane.
    pub pane: PaneId,
    /// Current incarnation.
    pub instance: Instance,
    /// Profile name.
    pub profile: Option<String>,
    /// Program basename (at most 64 bytes).
    pub program: String,
    /// The shell reports prompts (OSC 133).
    pub integrated: bool,
    /// The program ended (the pane is held).
    pub exited: Option<ExitDoc>,
    /// A command has been running since (daemon wall-clock ms).
    pub command_since_ms: Option<u64>,
    /// `program_running` (daily-driver 3.5): `None` unknown.
    pub program_running: Option<bool>,
    /// Activity monitoring on.
    pub monitor_activity: bool,
    /// Silence monitoring period in seconds; 0 off.
    pub monitor_silence_s: u32,
}

/// The layout document of one session (spec 6.4).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LayoutDoc {
    /// Revision; every change adds one.
    pub rev: u64,
    /// The daemon's wall clock when it built this document (ms since the
    /// Unix epoch; spec 5.7).
    pub daemon_now_ms: u64,
    /// Session.
    pub session: SessionId,
    /// Session name (spec 8.2).
    pub name: String,
    /// Session size in cells.
    pub cols: u16,
    /// Session size in cells.
    pub rows: u16,
    /// Size policy.
    pub policy: SizePolicy,
    /// Tabs, in order; at least one.
    pub tabs: Vec<TabDoc>,
    /// Active tab; one of `tabs`.
    pub active_tab: TabId,
    /// Parked panes, oldest first.
    pub tray: Vec<TrayDoc>,
    /// One entry per pane of the trees and the tray, no others.
    pub panes: Vec<PaneFacts>,
}

/// A job of a pane's jobs list (as `core::jobs::Job`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobStateDoc {
    /// Running in the background.
    Running,
    /// Stopped.
    Stopped,
    /// Done, not yet removed.
    Done,
}

/// One job.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobDoc {
    /// Job number (`%N`).
    pub number: u16,
    /// State.
    pub state: JobStateDoc,
    /// Command line, sanitised, display only (at most 1 KiB).
    pub command: String,
}

/// Variable-size data of one pane, sent as `PaneMeta{pane, meta}` (at most
/// 64 KiB encoded; spec 6.4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneMetaDoc {
    /// The hold banner of an ended pane (a message, at most 4 KiB).
    pub hold_text: Option<String>,
    /// The parsed jobs list (at most [`MAX_JOBS`]).
    pub jobs: Vec<JobDoc>,
}

impl PaneMetaDoc {
    /// Checks the caps: hold text at most 4 KiB without control
    /// characters, at most [`MAX_JOBS`] jobs with clean commands.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if let Some(h) = &self.hold_text
            && !is_clean(h, crate::text::MESSAGE_MAX)
        {
            return Err(ProtoError::Layout("hold text"));
        }
        if self.jobs.len() > MAX_JOBS {
            return Err(ProtoError::Layout("too many jobs"));
        }
        if self.jobs.iter().any(|j| !is_clean(&j.command, TITLE_MAX)) {
            return Err(ProtoError::Layout("job command"));
        }
        Ok(())
    }
}

fn check_tree(
    node: &Node,
    depth: usize,
    l: &Limits,
    seen: &mut BTreeSet<PaneId>,
) -> Result<(), ProtoError> {
    if depth > l.layout_depth {
        return Err(ProtoError::Layout("tree too deep"));
    }
    match node {
        Node::Leaf(p) => {
            if !seen.insert(*p) {
                return Err(ProtoError::Layout("pane listed twice"));
            }
            if seen.len() > l.layout_panes {
                return Err(ProtoError::Layout("too many panes"));
            }
            Ok(())
        }
        Node::Split {
            ratio_bits,
            first,
            second,
            ..
        } => {
            let r = Node::ratio(*ratio_bits);
            if !(r.is_finite() && r > 0.0 && r < 1.0) {
                return Err(ProtoError::Layout("ratio"));
            }
            check_tree(first, depth + 1, l, seen)?;
            check_tree(second, depth + 1, l, seen)
        }
    }
}

impl LayoutDoc {
    /// Validates a received document (spec 6.4, 6.13): every cap of
    /// [`Limits`] (tabs, panes, tree depth, tray), well-formed trees with
    /// ratios in `(0, 1)`, every pane in exactly one tree or the tray,
    /// focus, zoom and history inside their tab, an existing active tab,
    /// exactly one [`PaneFacts`] per pane, clean strings within their caps,
    /// and a session size of 1 to 4096 in each dimension.
    pub fn validate(&self, l: &Limits) -> Result<(), ProtoError> {
        if !is_session_name(&self.name) {
            return Err(ProtoError::Layout("session name"));
        }
        if !(1..=4096).contains(&self.cols) || !(1..=4096).contains(&self.rows) {
            return Err(ProtoError::Layout("session size"));
        }
        if let SizePolicy::Fixed { cols, rows } = self.policy
            && (!(1..=4096).contains(&cols) || !(1..=4096).contains(&rows))
        {
            return Err(ProtoError::Layout("fixed size"));
        }
        if self.tabs.is_empty() {
            return Err(ProtoError::Layout("no tabs"));
        }
        if self.tabs.len() > l.layout_tabs {
            return Err(ProtoError::Layout("too many tabs"));
        }
        if self.tray.len() > l.layout_tray {
            return Err(ProtoError::Layout("too many parked panes"));
        }
        let mut seen = BTreeSet::new();
        let mut tab_ids = BTreeSet::new();
        for t in &self.tabs {
            if !tab_ids.insert(t.id) {
                return Err(ProtoError::Layout("tab listed twice"));
            }
            if let Some(n) = &t.name
                && !is_clean(n, TITLE_MAX)
            {
                return Err(ProtoError::Layout("tab name"));
            }
            let mut in_tab = BTreeSet::new();
            check_tree(&t.root, 1, l, &mut in_tab)?;
            if !in_tab.contains(&t.focused)
                || t.zoomed.is_some_and(|z| !in_tab.contains(&z))
                || t.history.len() > in_tab.len()
                || t.history.iter().any(|h| !in_tab.contains(h))
            {
                return Err(ProtoError::Layout("focus, zoom or history outside its tab"));
            }
            match t.progress {
                Progress::Normal(p) | Progress::Error(p) | Progress::Paused(p) if p > 100 => {
                    return Err(ProtoError::Layout("progress"));
                }
                _ => {}
            }
            for p in in_tab {
                if !seen.insert(p) {
                    return Err(ProtoError::Layout("pane in two tabs"));
                }
            }
        }
        if !tab_ids.contains(&self.active_tab) {
            return Err(ProtoError::Layout("active tab"));
        }
        for c in &self.tray {
            if !seen.insert(c.pane) {
                return Err(ProtoError::Layout("parked pane also in a tab"));
            }
            if !is_clean(&c.title, TITLE_MAX) {
                return Err(ProtoError::Layout("card title"));
            }
        }
        if seen.len() > l.layout_panes {
            return Err(ProtoError::Layout("too many panes"));
        }
        let mut facts = BTreeSet::new();
        for f in &self.panes {
            if !facts.insert(f.pane) {
                return Err(ProtoError::Layout("facts listed twice"));
            }
            if f.profile.as_deref().is_some_and(|p| !is_clean(p, NAME_MAX))
                || !is_clean(&f.program, NAME_MAX)
            {
                return Err(ProtoError::Layout("pane facts text"));
            }
        }
        if facts != seen {
            return Err(ProtoError::Layout("facts do not match the panes"));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    /// A valid sample document for other modules' tests.
    pub(crate) fn doc() -> super::LayoutDoc {
        super::tests::sample()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(p: u64) -> PaneFacts {
        PaneFacts {
            pane: PaneId(p),
            instance: Instance(1),
            profile: Some("default".into()),
            program: "bash".into(),
            integrated: true,
            exited: None,
            command_since_ms: None,
            program_running: Some(false),
            monitor_activity: false,
            monitor_silence_s: 0,
        }
    }

    fn split(a: u64, b: u64) -> Node {
        Node::Split {
            axis: Axis::Horizontal,
            ratio_bits: 0.5f32.to_bits(),
            first: Box::new(Node::Leaf(PaneId(a))),
            second: Box::new(Node::Leaf(PaneId(b))),
        }
    }

    pub(crate) fn sample() -> LayoutDoc {
        LayoutDoc {
            rev: 3,
            daemon_now_ms: 1_763_300_000_000,
            session: SessionId(7),
            name: "work".into(),
            cols: 120,
            rows: 40,
            policy: SizePolicy::Smallest,
            tabs: vec![
                TabDoc {
                    id: TabId(10),
                    name: None,
                    root: split(1, 2),
                    focused: PaneId(2),
                    zoomed: Some(PaneId(2)),
                    history: vec![PaneId(1), PaneId(2)],
                    bell: false,
                    activity: true,
                    progress: Progress::Normal(40),
                },
                TabDoc {
                    id: TabId(11),
                    name: Some("logs".into()),
                    root: Node::Leaf(PaneId(3)),
                    focused: PaneId(3),
                    zoomed: None,
                    history: vec![],
                    bell: true,
                    activity: false,
                    progress: Progress::None,
                },
            ],
            active_tab: TabId(10),
            tray: vec![TrayDoc {
                pane: PaneId(4),
                from_tab: TabId(10),
                parked_ms: 1_763_299_000_000,
                started_ms: 1_763_298_000_000,
                state: TaskStateDoc::Running,
                bell: false,
                activity: true,
                unseen: false,
                title: "make".into(),
            }],
            panes: (1..=4).map(facts).collect(),
        }
    }

    #[test]
    fn sample_validates_and_round_trips() {
        let d = sample();
        d.validate(&Limits::default()).unwrap();
        let b = postcard::to_stdvec(&d).unwrap();
        assert_eq!(postcard::from_bytes::<LayoutDoc>(&b).unwrap(), d);
        let m = PaneMetaDoc {
            hold_text: Some("exited".into()),
            jobs: vec![JobDoc {
                number: 1,
                state: JobStateDoc::Stopped,
                command: "vim".into(),
            }],
        };
        m.validate().unwrap();
        let b = postcard::to_stdvec(&m).unwrap();
        assert_eq!(postcard::from_bytes::<PaneMetaDoc>(&b).unwrap(), m);
    }

    #[test]
    fn hostile_documents_are_refused() {
        let l = Limits::default();
        type Mutation = Box<dyn Fn(&mut LayoutDoc)>;
        let bad: Vec<(&str, Mutation)> = vec![
            ("name", Box::new(|d| d.name = "a b".into())),
            ("size", Box::new(|d| d.cols = 0)),
            ("no tabs", Box::new(|d| d.tabs.clear())),
            ("active", Box::new(|d| d.active_tab = TabId(99))),
            ("dup tab", Box::new(|d| d.tabs[1].id = TabId(10))),
            (
                "pane twice",
                Box::new(|d| d.tabs[1].root = Node::Leaf(PaneId(1))),
            ),
            ("focus", Box::new(|d| d.tabs[0].focused = PaneId(3))),
            ("zoom", Box::new(|d| d.tabs[0].zoomed = Some(PaneId(3)))),
            ("history", Box::new(|d| d.tabs[0].history.push(PaneId(4)))),
            (
                "ratio nan",
                Box::new(|d| {
                    if let Node::Split { ratio_bits, .. } = &mut d.tabs[0].root {
                        *ratio_bits = f32::NAN.to_bits();
                    }
                }),
            ),
            (
                "ratio one",
                Box::new(|d| {
                    if let Node::Split { ratio_bits, .. } = &mut d.tabs[0].root {
                        *ratio_bits = 1.0f32.to_bits();
                    }
                }),
            ),
            ("tray dup", Box::new(|d| d.tray[0].pane = PaneId(1))),
            ("title", Box::new(|d| d.tray[0].title = "\x1b]0;x".into())),
            (
                "facts missing",
                Box::new(|d| {
                    d.panes.pop();
                }),
            ),
            ("facts extra", Box::new(|d| d.panes.push(facts(9)))),
            ("facts twice", Box::new(|d| d.panes[0].pane = PaneId(2))),
            (
                "progress",
                Box::new(|d| d.tabs[0].progress = Progress::Error(101)),
            ),
            (
                "tab name",
                Box::new(|d| d.tabs[0].name = Some("x".repeat(TITLE_MAX + 1))),
            ),
        ];
        for (what, f) in bad {
            let mut d = sample();
            f(&mut d);
            assert!(d.validate(&l).is_err(), "{what} accepted");
        }
    }

    /// Postcard bytes of `depth` nested splits whose second children are
    /// left out (decoding stops at the first error, so a hostile prefix is
    /// enough), then one leaf.
    fn deep_prefix(depth: usize) -> Vec<u8> {
        let one = postcard::to_stdvec(&split(1, 2)).unwrap();
        let leaf = postcard::to_stdvec(&Node::Leaf(PaneId(1))).unwrap();
        let header = &one[..one.len() - 2 * leaf.len()];
        let mut out = Vec::with_capacity(header.len() * depth + leaf.len());
        for _ in 0..depth {
            out.extend_from_slice(header);
        }
        out.extend_from_slice(&leaf);
        out
    }

    /// A chain of `depth` splits, built without recursion.
    fn deep_tree(depth: usize) -> Node {
        let mut n = Node::Leaf(PaneId(0));
        for i in 1..=depth as u64 {
            n = Node::Split {
                axis: Axis::Vertical,
                ratio_bits: 0.5f32.to_bits(),
                first: Box::new(n),
                second: Box::new(Node::Leaf(PaneId(i))),
            };
        }
        n
    }

    #[test]
    fn hostile_deep_trees_are_refused_while_decoding() {
        // 150 000 levels overflowed the stack in the derived decoder (I1
        // B1). A small stack proves the bound.
        std::thread::Builder::new()
            .stack_size(512 << 10)
            .spawn(|| {
                assert!(postcard::from_bytes::<Node>(&deep_prefix(150_000)).is_err());
                NODE_DEPTH.with(|c| assert_eq!(c.get(), 0));
                // Inside a whole document.
                let mut d = sample();
                d.tabs[1].root = Node::Leaf(PaneId(0x55));
                d.tabs[1].focused = PaneId(0x55);
                let enc = postcard::to_stdvec(&d).unwrap();
                let leaf = postcard::to_stdvec(&Node::Leaf(PaneId(0x55))).unwrap();
                let at = enc
                    .windows(leaf.len())
                    .position(|w| w == leaf.as_slice())
                    .unwrap();
                // The splice point is the root: one level there decodes.
                // (`Split` header, the leaf twice, the rest of the document).
                let one = deep_prefix(1);
                let mut shallow = enc[..at].to_vec();
                shallow.extend_from_slice(&one);
                shallow.extend_from_slice(&enc[at..]);
                let got = postcard::from_bytes::<LayoutDoc>(&shallow).unwrap();
                assert!(matches!(got.tabs[1].root, Node::Split { .. }));
                let mut hostile = enc[..at].to_vec();
                hostile.extend_from_slice(&deep_prefix(150_000));
                assert!(postcard::from_bytes::<LayoutDoc>(&hostile).is_err());
                NODE_DEPTH.with(|c| assert_eq!(c.get(), 0));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn trees_up_to_the_decode_depth_decode_clone_and_drop() {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let t = deep_tree(NODE_DECODE_DEPTH - 1);
                let b = postcard::to_stdvec(&t).unwrap();
                let back = postcard::from_bytes::<Node>(&b).unwrap();
                let copy = back.clone();
                assert_eq!(copy, t);
                assert_eq!(copy.panes().len(), NODE_DECODE_DEPTH);
                drop((back, copy, t));
                // One level more is refused.
                let b = postcard::to_stdvec(&deep_tree(NODE_DECODE_DEPTH)).unwrap();
                assert!(postcard::from_bytes::<Node>(&b).is_err());
                NODE_DEPTH.with(|c| assert_eq!(c.get(), 0));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn caps_on_depth_tabs_and_tray() {
        let small = Limits {
            layout_depth: 1,
            ..Limits::default()
        };
        assert!(sample().validate(&small).is_err());
        let small = Limits {
            layout_tabs: 1,
            ..Limits::default()
        };
        assert!(sample().validate(&small).is_err());
        let small = Limits {
            layout_tray: 0,
            ..Limits::default()
        };
        assert!(sample().validate(&small).is_err());
        let small = Limits {
            layout_panes: 3,
            ..Limits::default()
        };
        assert!(sample().validate(&small).is_err());
    }
}
