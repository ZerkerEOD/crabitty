//! The overview (feature `OVERVIEW`): the tree of a daemon's sessions,
//! tabs and panes in one answer (`TreeRequest`, answered `SessionTree`),
//! and the visible screens of one pane without attaching (`PanePeek`,
//! answered `PanePeeked`).
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields here is the wire order.
//!
//! Every string is another party's text: a pane's title and folder come
//! from the program running in it. The codec refuses one over its cap;
//! [`TreeSession::sanitize`] removes control and bidirectional characters,
//! and both ends call it (the daemon when it builds a tree, the client when
//! it receives one).

use serde::{Deserialize, Serialize};

use crate::ids::{PaneId, TabId};
use crate::msg::SessionInfo;
use crate::text::{self, NAME_MAX, PATH_MAX, TITLE_MAX};
use crate::{Limits, ProtoError};

/// Most bytes of [`TreePane::program`] (as `PaneFacts.program`).
pub const PROGRAM_MAX: usize = 64;

/// Most bytes of a `SessionTree` body: the cap of a large control kind
/// (`Limits::large_control_bytes`, as `SessionList`). A daemon whose tree
/// would be larger drops parts of it and sets `truncated`.
pub const TREE_BYTES_MAX: usize = 1 << 20;

/// Most bytes of `PanePeeked.container`: 960 KiB, the cap of a capture's
/// text, which keeps the whole body under the large control cap.
pub const PEEK_CONTAINER_MAX: usize = 960 << 10;

/// One session of a `SessionTree`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreeSession {
    /// Its `ls` entry, exactly as `SessionList` carries it.
    pub info: SessionInfo,
    /// Its tabs, in order.
    pub tabs: Vec<TreeTab>,
    /// Its parked panes, oldest first.
    pub parked: Vec<TreePane>,
}

/// One tab of a [`TreeSession`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreeTab {
    /// The tab.
    pub tab: TabId,
    /// The tab's own name, when it was given one (at most
    /// [`TITLE_MAX`] bytes).
    pub name: Option<String>,
    /// It is the session's active tab.
    pub active: bool,
    /// Its panes in layout order (the split tree, first to second).
    pub panes: Vec<TreePane>,
}

/// One pane of a [`TreeTab`] or of the parked panes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreePane {
    /// The pane.
    pub pane: PaneId,
    /// The title its program set (at most [`TITLE_MAX`] bytes; a parked
    /// pane of a dormant session has its card title).
    pub title: String,
    /// The folder the daemon keeps for it (at most [`PATH_MAX`] bytes);
    /// `None` when unknown or left out to fit.
    pub cwd: Option<String>,
    /// The program's name (at most [`PROGRAM_MAX`] bytes); empty when
    /// unknown or left out to fit.
    pub program: String,
    /// Columns (0 unknown).
    pub cols: u16,
    /// Rows (0 unknown).
    pub rows: u16,
    /// It is the focused pane of its tab (false for a parked pane).
    pub focused: bool,
    /// A program other than its shell runs in it; `None` unknown.
    pub running: Option<bool>,
    /// Its program ended.
    pub exited: bool,
    /// A command has been running since (daemon wall clock, ms since the
    /// Unix epoch), when the shell integration says so.
    pub command_since_ms: Option<u64>,
}

fn n(what: &'static str, len: usize, max: usize) -> Result<(), ProtoError> {
    if len > max {
        Err(ProtoError::TooLarge {
            what,
            limit: max as u64,
        })
    } else {
        Ok(())
    }
}

impl TreePane {
    pub(crate) fn check(&self) -> Result<(), ProtoError> {
        n("pane title", self.title.len(), TITLE_MAX)?;
        n(
            "pane folder",
            self.cwd.as_ref().map_or(0, String::len),
            PATH_MAX,
        )?;
        n("program name", self.program.len(), PROGRAM_MAX)
    }

    /// Removes control and bidirectional characters from every string and
    /// cuts each to its cap.
    pub fn sanitize(&mut self) {
        self.title = text::sanitize(&self.title, TITLE_MAX);
        self.cwd = self.cwd.as_deref().map(|c| text::sanitize(c, PATH_MAX));
        self.program = text::sanitize(&self.program, PROGRAM_MAX);
    }
}

impl TreeSession {
    /// Checks the caps of one session: its name, its tabs (at most
    /// `layout_tabs`), its parked panes (at most `layout_tray`), its panes
    /// over its tabs and tray together (at most `layout_panes`), and every
    /// string.
    ///
    /// # Errors
    /// [`ProtoError::TooLarge`] naming the first value over its cap.
    pub fn check(&self, l: &Limits) -> Result<(), ProtoError> {
        n("session name", self.info.name.len(), NAME_MAX)?;
        n("tree tabs", self.tabs.len(), l.layout_tabs)?;
        n("tree parked panes", self.parked.len(), l.layout_tray)?;
        let mut panes = self.parked.len();
        for t in &self.tabs {
            n(
                "tab name",
                t.name.as_ref().map_or(0, String::len),
                TITLE_MAX,
            )?;
            panes = panes.saturating_add(t.panes.len());
            n("tree panes", panes, l.layout_panes)?;
            for p in &t.panes {
                p.check()?;
            }
        }
        for p in &self.parked {
            p.check()?;
        }
        Ok(())
    }

    /// Removes control and bidirectional characters from every string of
    /// the session and cuts each to its cap.
    pub fn sanitize(&mut self) {
        self.info.name = text::sanitize(&self.info.name, NAME_MAX);
        for t in &mut self.tabs {
            t.name = t.name.as_deref().map(|x| text::sanitize(x, TITLE_MAX));
            for p in &mut t.panes {
                p.sanitize();
            }
        }
        for p in &mut self.parked {
            p.sanitize();
        }
    }

    /// Every pane of the session: the tabs' in order, then the parked ones.
    pub fn panes_mut(&mut self) -> impl Iterator<Item = &mut TreePane> {
        self.tabs
            .iter_mut()
            .flat_map(|t| t.panes.iter_mut())
            .chain(self.parked.iter_mut())
    }
}

/// The size of a `SessionTree` body with these fields (its postcard
/// encoding, as the codec sends it).
#[must_use]
pub fn tree_body_len(sessions: &[TreeSession], truncated: bool) -> usize {
    postcard::to_stdvec(&(sessions, truncated)).map_or(usize::MAX, |v| v.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::SessionId;
    use crate::intent::SizePolicy;

    fn pane(p: u64) -> TreePane {
        TreePane {
            pane: PaneId(p),
            title: "vim\u{1b}[31m notes\u{202e}".into(),
            cwd: Some("/srv/\u{7}app".into()),
            program: "vim".into(),
            cols: 80,
            rows: 24,
            focused: true,
            running: Some(true),
            exited: false,
            command_since_ms: None,
        }
    }

    fn session() -> TreeSession {
        TreeSession {
            info: SessionInfo {
                id: SessionId(1),
                name: "work".into(),
                tabs: 1,
                panes: 2,
                cols: 80,
                rows: 24,
                policy: SizePolicy::Smallest,
                clients: 0,
                created_ms: 1,
                last_attached_ms: None,
                dormant: false,
                tmux: false,
                last_active_ms: None,
                running: true,
            },
            tabs: vec![TreeTab {
                tab: TabId(2),
                name: Some("a\u{9b}b".into()),
                active: true,
                panes: vec![pane(3)],
            }],
            parked: vec![pane(4)],
        }
    }

    #[test]
    fn sanitize_cleans_every_string() {
        let mut s = session();
        s.sanitize();
        assert_eq!(s.tabs[0].name.as_deref(), Some("ab"));
        for p in s.panes_mut() {
            assert_eq!(p.title, "vim[31m notes");
            assert_eq!(p.cwd.as_deref(), Some("/srv/app"));
        }
    }

    #[test]
    fn the_body_length_is_the_encoded_length() {
        let s = vec![session()];
        let mut b = postcard::to_stdvec(&s).unwrap();
        b.push(1);
        assert_eq!(tree_body_len(&s, true), b.len());
    }
}
