//! A folder to go to, which may be written another way than its row: through
//! a link, or in another letter case where the system does not mind it. The
//! rule is the reading side's ([`paths::row_of`]).

use std::path::PathBuf;

use crate::model::{NodeId, NodeKind, Snapshot};
use crate::scan::paths;

/// A folder to go to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// As it was given.
    pub folder: PathBuf,
    /// The rows it was last looked for in; none before the first time.
    looked_in: Vec<PathBuf>,
    /// The row found there, and whether it is this very folder.
    found: Option<(PathBuf, bool)>,
}

impl Wanted {
    /// Nothing is looked up yet.
    #[must_use]
    pub fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            looked_in: Vec::new(),
            found: None,
        }
    }

    /// The row of the folder or of the nearest one above it, and whether it
    /// is this very folder. The rule asks the disk, so it is asked again
    /// only when there are other rows, not for every new fact about them.
    pub fn row(&mut self, snap: &Snapshot) -> Option<(NodeId, bool)> {
        let same = self.looked_in.iter().eq(snap.nodes.iter().map(|n| &n.path));
        if !same {
            let locations: Vec<PathBuf> = snap
                .nodes
                .iter()
                .filter(|n| n.kind == NodeKind::Location)
                .map(|n| n.path.clone())
                .collect();
            let rows: Vec<_> = snap.nodes.iter().map(|n| n.path.as_path()).collect();
            self.found = paths::row_of(&locations, &rows, &self.folder)
                .map(|(row, very)| (row.to_path_buf(), very));
            self.looked_in = snap.nodes.iter().map(|n| n.path.clone()).collect();
        }
        let (row, very) = self.found.as_ref()?;
        // Of a location and a repository in one folder the repository.
        snap.nodes
            .iter()
            .filter(|n| n.path == *row)
            .max_by_key(|n| (n.kind != NodeKind::Location, n.id))
            .map(|n| (n.id, *very))
    }
}
