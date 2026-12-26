//! From a snapshot to the rows on the screen: the tree or the flat list,
//! what is open, the filters, the order, pins and hidden rows.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::view_state::{Sort, ViewState};
use crate::model::{Node, NodeId, NodeKind, Snapshot};

/// Deepest tree drawn (a reading side that made a loop cannot hang us).
const MAX_DEPTH: u16 = 64;

/// What is shown only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// Words that must all be in the name or path.
    pub find: String,
    /// Only with changes.
    pub changes: bool,
    /// Only with commits not pushed.
    pub not_pushed: bool,
    /// Only with agent runs.
    pub agents: bool,
}

impl Filter {
    /// Whether anything is left out.
    #[must_use]
    pub fn active(&self) -> bool {
        self.changes || self.not_pushed || self.agents || !self.find.trim().is_empty()
    }
}

/// One row on the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Its node.
    pub node: NodeId,
    /// Levels it is moved to the right.
    pub depth: u16,
    /// Whether it is open; `None` when nothing is below it.
    pub open: Option<bool>,
    /// The name drawn.
    pub name: String,
    /// Pinned to the top.
    pub pinned: bool,
    /// Hidden, and shown because the person asked for hidden rows.
    pub hidden: bool,
}

/// Whether a kind of row is open when the person said nothing about it.
fn open_at_first(kind: NodeKind) -> bool {
    kind == NodeKind::Location
}

/// Whether `node` is open.
#[must_use]
pub fn is_open(view: &ViewState, node: &Node) -> bool {
    view.open
        .get(&node.path)
        .copied()
        .unwrap_or_else(|| open_at_first(node.kind))
}

/// The node's location.
fn root_of<'a>(snap: &'a Snapshot, node: &'a Node) -> &'a Node {
    let mut at = node;
    for _ in 0..MAX_DEPTH {
        match at.parent.and_then(|p| get(snap, p)) {
            Some(up) => at = up,
            None => break,
        }
    }
    at
}

/// A node by its id.
#[must_use]
pub fn get(snap: &Snapshot, id: NodeId) -> Option<&Node> {
    snap.nodes.get(usize::try_from(id).ok()?)
}

/// The path below its location, for finding and for the flat list.
fn short_path(snap: &Snapshot, node: &Node) -> String {
    let root = root_of(snap, node);
    match node.path.strip_prefix(&root.path) {
        Ok(rest) if !rest.as_os_str().is_empty() => rest.to_string_lossy().into_owned(),
        _ => node.name.clone(),
    }
}

fn changes(node: &Node) -> u32 {
    match &node.repo {
        Some(r) => r
            .staged
            .saturating_add(r.changed)
            .saturating_add(r.untracked)
            .saturating_add(r.conflicts),
        None => node.totals.with_changes,
    }
}

struct Builder<'a> {
    snap: &'a Snapshot,
    view: &'a ViewState,
    filter: &'a Filter,
    words: Vec<String>,
    show_hidden: bool,
    pins: BTreeSet<&'a Path>,
    hidden: BTreeSet<&'a Path>,
    /// Whether the node or anything below it passes the filter.
    keep: Vec<bool>,
    rows: Vec<Row>,
}

impl<'a> Builder<'a> {
    fn passes(&self, node: &Node) -> bool {
        let f = self.filter;
        if !f.active() {
            return true;
        }
        let repo = node.repo.as_ref();
        if f.changes && !repo.is_some_and(crate::model::RepoFacts::has_changes) {
            return false;
        }
        if f.not_pushed && !repo.is_some_and(crate::model::RepoFacts::not_pushed) {
            return false;
        }
        if f.agents && node.runs.is_empty() {
            return false;
        }
        if self.words.is_empty() {
            return true;
        }
        // A location matches by what it is called; what is below it is
        // matched without the location's own path, which all share.
        let mut hay = if node.kind == NodeKind::Location {
            node.path.to_string_lossy().into_owned()
        } else {
            short_path(self.snap, node)
        };
        hay.push('\n');
        hay.push_str(&node.name);
        let hay = hay.to_lowercase();
        self.words.iter().all(|w| hay.contains(w))
    }

    fn mark(&mut self, id: NodeId, depth: u16) -> bool {
        let snap = self.snap;
        let Some(node) = get(snap, id) else {
            return false;
        };
        if depth > MAX_DEPTH {
            return false;
        }
        let mut keep = self.passes(node);
        for c in &node.children {
            keep |= self.mark(*c, depth + 1);
        }
        self.keep[id as usize] = keep;
        keep
    }

    fn shown(&self, node: &Node) -> bool {
        self.keep[node.id as usize]
            && (self.show_hidden || !self.hidden.contains(node.path.as_path()))
    }

    /// Pinned, so drawn at the top and not in its place. A repository in the
    /// very folder of its location goes where the location goes.
    fn elsewhere(&self, node: &Node) -> bool {
        self.pins.contains(node.path.as_path())
            && node
                .parent
                .and_then(|p| get(self.snap, p))
                .is_none_or(|p| p.path != node.path)
    }

    fn sort(&self, ids: &mut [NodeId]) {
        let key = |id: &NodeId| {
            let n = get(self.snap, *id);
            let order = match self.view.sort {
                Sort::LastUsed => n.and_then(|n| n.last_used_ms).unwrap_or(0),
                Sort::Changes => n.map_or(0, |n| u64::from(changes(n))),
                Sort::Name => 0,
            };
            (
                Reverse(order),
                n.map(|n| n.name.to_lowercase()).unwrap_or_default(),
            )
        };
        ids.sort_by_cached_key(key);
    }

    fn row(&self, node: &Node, depth: u16, open: Option<bool>, name: String) -> Row {
        Row {
            node: node.id,
            depth,
            open,
            name,
            pinned: self.pins.contains(node.path.as_path()),
            hidden: self.hidden.contains(node.path.as_path()),
        }
    }

    /// The node and what is open below it. `top`: it is drawn as a pin.
    fn tree(&mut self, id: NodeId, depth: u16, top: bool) {
        let snap = self.snap;
        let Some(node) = get(snap, id) else { return };
        if depth > MAX_DEPTH || !self.shown(node) {
            return;
        }
        if !top && self.elsewhere(node) {
            return;
        }
        let mut below: Vec<NodeId> = node
            .children
            .iter()
            .copied()
            .filter(|c| get(snap, *c).is_some_and(|n| self.shown(n) && !self.elsewhere(n)))
            .collect();
        let open = (!below.is_empty()).then(|| self.filter.active() || is_open(self.view, node));
        let row = self.row(node, depth, open, node.name.clone());
        self.rows.push(row);
        if open == Some(true) {
            self.sort(&mut below);
            for c in below {
                self.tree(c, depth + 1, false);
            }
        }
    }

    fn flat(&mut self) {
        let snap = self.snap;
        let mut ids: Vec<NodeId> = snap
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Repository | NodeKind::Worktree))
            // Not `shown`: a repository is no match only because one of its
            // worktrees is, which has a row of its own here.
            .filter(|n| self.passes(n) && !self.under_hidden(n))
            .map(|n| n.id)
            .collect();
        self.sort(&mut ids);
        let place = |id: &NodeId| {
            get(snap, *id)
                .and_then(|n| self.view.pins.iter().position(|p| *p == n.path))
                .unwrap_or(usize::MAX)
        };
        ids.sort_by_key(place);
        for id in ids {
            let Some(node) = get(snap, id) else { continue };
            let main = (node.kind == NodeKind::Worktree)
                .then(|| node.parent.and_then(|p| get(snap, p)))
                .flatten()
                .filter(|p| p.kind == NodeKind::Repository);
            let name = match main {
                Some(p) => format!("{} \u{21b3} {}", p.name, node.name),
                None => short_path(snap, node),
            };
            let row = self.row(node, 0, None, name);
            self.rows.push(row);
        }
    }

    /// Hidden itself or below something hidden.
    fn under_hidden(&self, node: &Node) -> bool {
        if self.show_hidden {
            return false;
        }
        let mut at = Some(node);
        for _ in 0..MAX_DEPTH {
            let Some(n) = at else { break };
            if self.hidden.contains(n.path.as_path()) {
                return true;
            }
            at = n.parent.and_then(|p| get(self.snap, p));
        }
        false
    }
}

/// The rows of `snap` as `view` and `filter` want them.
#[must_use]
pub fn build(snap: &Snapshot, view: &ViewState, filter: &Filter, show_hidden: bool) -> Vec<Row> {
    let mut b = Builder {
        snap,
        view,
        filter,
        words: filter
            .find
            .split_whitespace()
            .map(str::to_lowercase)
            .collect(),
        show_hidden,
        pins: view.pins.iter().map(PathBuf::as_path).collect(),
        hidden: view.hidden.iter().map(PathBuf::as_path).collect(),
        keep: vec![false; snap.nodes.len()],
        rows: Vec::new(),
    };
    if view.flat {
        b.flat();
        return b.rows;
    }
    for r in &snap.roots {
        b.mark(*r, 0);
    }
    for p in &view.pins {
        // A location that is itself a repository has two nodes of one path:
        // the upper one, which holds the other, is the pinned row.
        if let Some(n) = snap.nodes.iter().find(|n| n.path == *p)
            && !b.under_hidden(n)
        {
            b.tree(n.id, 0, true);
        }
    }
    for r in &snap.roots {
        b.tree(*r, 0, false);
    }
    b.rows
}

/// The row for `folder`: the row of that folder, else of the nearest folder
/// above it. Of a location and a repository in one folder the repository
/// (the lower row).
#[must_use]
pub fn nearest(snap: &Snapshot, folder: &Path) -> Option<NodeId> {
    snap.nodes
        .iter()
        .filter(|n| folder.starts_with(&n.path))
        .max_by_key(|n| {
            (
                n.path.components().count(),
                n.kind != NodeKind::Location,
                n.id,
            )
        })
        .map(|n| n.id)
}
