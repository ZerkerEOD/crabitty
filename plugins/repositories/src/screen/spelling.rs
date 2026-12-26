//! One folder, written in more than one way: through a link, or in another
//! letter case where the system does not mind it. The rows are written as
//! the person wrote their location; the terminal, a shell or the person may
//! name the same folder otherwise.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::rows;
use crate::model::{NodeKind, Snapshot};
use crate::scan::paths;

/// `folder` as it is written below `above`: `above` itself and the rest of
/// `folder` as the disk has it. `None` when it does not lie there. Compared
/// by the reading side's rule ([`paths::key`], [`paths::real_key`]); looks
/// at the disk to follow links.
#[must_use]
pub fn in_words_of(above: &Path, folder: &Path) -> Option<PathBuf> {
    // The parts of `path` after those of `top`; both hold a folder and the
    // same folder's key, which has as many parts.
    let rest = |path: &Path, top: &Path| -> PathBuf {
        let mut out = above.to_owned();
        out.extend(path.components().skip(top.components().count()));
        out
    };
    let real_top = paths::real_key(above);
    if paths::real_key(folder).starts_with(&real_top) {
        let real = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
        return Some(rest(&real, &real_top));
    }
    // A folder that is gone, or a link inside the location.
    paths::is_under(folder, above).then(|| rest(folder, above))
}

/// A folder to go to, and how it is written below each place it may be in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// As it was given.
    pub folder: PathBuf,
    /// Asked of the disk once for each place, not with every snapshot.
    known: HashMap<PathBuf, Option<PathBuf>>,
}

impl Wanted {
    /// Nothing is looked up yet.
    #[must_use]
    pub fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            known: HashMap::new(),
        }
    }

    /// The folder in the words of the rows: the way of writing it that
    /// comes nearest to a row. As it was given when a row is written so, or
    /// when no other way comes nearer.
    pub fn in_rows(&mut self, snap: &Snapshot) -> PathBuf {
        let far = |p: &Path| {
            rows::nearest(snap, p)
                .and_then(|id| rows::get(snap, id))
                .map_or(usize::MAX, |n| {
                    p.components()
                        .count()
                        .saturating_sub(n.path.components().count())
                })
        };
        let mut best = (far(&self.folder), self.folder.clone());
        if best.0 == 0 {
            return best.1;
        }
        // The locations, and the worktrees that lie in none of them.
        let places = snap.nodes.iter().filter(|n| {
            n.kind == NodeKind::Location
                || (n.kind == NodeKind::Worktree && n.worktree_of.is_some())
        });
        for place in places {
            let found = self
                .known
                .entry(place.path.clone())
                .or_insert_with(|| in_words_of(&place.path, &self.folder));
            if let Some(p) = found
                && far(p) < best.0
            {
                best = (far(p), p.clone());
            }
        }
        best.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a folder beside a location taken for one in it,
    /// or the rest of a path lost or written in lower case.
    #[test]
    fn a_folder_is_written_as_its_location_is() {
        let top = std::env::temp_dir().join("rs-spelling-not-there");
        assert_eq!(
            in_words_of(&top, &top.join("Group").join("Beta")),
            Some(top.join("Group").join("Beta"))
        );
        assert_eq!(in_words_of(&top, &top), Some(top.clone()));
        let beside = std::env::temp_dir().join("rs-spelling-not-there-2");
        assert_eq!(in_words_of(&top, &beside), None);
        let other = std::env::temp_dir().join("RS-Spelling-Not-There");
        let found = in_words_of(&other, &top.join("Beta"));
        assert_eq!(found, paths::FOLD.then(|| other.join("Beta")));
    }

    /// Broken, this shows a real path not found below a location that is a
    /// link.
    #[cfg(unix)]
    #[test]
    fn links_are_followed_on_both_sides() {
        let t = std::env::temp_dir().join(format!("rs-spelling-{}", std::process::id()));
        let real = t.join("real");
        std::fs::create_dir_all(real.join("Beta")).expect("folders");
        let link = t.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("a link");
        let (a, b) = (
            in_words_of(&link, &real.join("Beta")),
            in_words_of(&real, &link.join("Beta")),
        );
        let _ = std::fs::remove_dir_all(&t);
        assert_eq!(a, Some(link.join("Beta")));
        assert_eq!(b, Some(real.join("Beta")));
    }
}
