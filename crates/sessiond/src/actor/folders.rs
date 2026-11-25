//! The folder saved for each pane.
//!
//! The folder saved for a pane is the one its program is in now, as the
//! operating system tells it ([`crate::panes::PaneHandle::process_cwd`]).
//! When that cannot be used, it is the folder the actor keeps for the
//! pane: the one the program last reported (OSC 7) or the one the pane
//! started in. See [`saved_folder`] for what "cannot be used" covers.

use std::path::{Path, PathBuf};

use crabitty_session_proto::ids::PaneId;

use super::Actor;

/// What Linux appends to the link of a working directory that was
/// removed.
const REMOVED: &str = " (deleted)";

/// The folder to save for a pane: `real` (what the operating system tells
/// about its program) when it can be used, else `stored` (what the program
/// last reported, or where the pane started).
///
/// `real` is not used when it is
///
/// - absent: the platform does not tell, the program ended, or the link
///   cannot be read (a program that changed user);
/// - not valid UTF-8, not absolute, longer than the bound of a saved
///   folder, or holding a character a layout file refuses (the file would
///   drop it and save no folder at all);
/// - on Linux, a name ending in the mark of a removed folder. A folder
///   whose own name ends that way cannot be told apart and is treated the
///   same.
///
/// `stored` is passed on as it is: `SavedLaunch::from_facts` checks it as
/// before, and a restore checks the folder again whatever was saved.
pub(super) fn saved_folder(real: Option<PathBuf>, stored: Option<&PathBuf>) -> Option<PathBuf> {
    real.filter(|p| usable(p)).or_else(|| stored.cloned())
}

fn usable(p: &Path) -> bool {
    p.to_str().is_some_and(|s| {
        crate::persist::clean_cwd(s) && !(cfg!(target_os = "linux") && s.ends_with(REMOVED))
    })
}

impl Actor {
    /// The folder to save for a pane ([`saved_folder`]).
    pub(super) fn pane_folder(&self, pane: PaneId) -> Option<PathBuf> {
        let st = self.panes.get(&pane);
        // A program that ended has no folder, and its process id may be
        // another program's by now.
        let real = if st.is_some_and(|s| s.exited.is_none()) {
            self.h.panes().get(pane).and_then(|h| h.process_cwd())
        } else {
            None
        };
        saved_folder(real, st.and_then(|s| s.cwd.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(s: &str) -> Option<PathBuf> {
        Some(PathBuf::from(s))
    }

    #[test]
    fn the_real_folder_comes_first() {
        let stored = PathBuf::from("/reported");
        assert_eq!(saved_folder(path("/real"), Some(&stored)), path("/real"));
        assert_eq!(saved_folder(path("/real"), None), path("/real"));
    }

    #[test]
    fn the_stored_folder_is_used_when_the_real_one_cannot_be() {
        let stored = PathBuf::from("/reported");
        // Not readable, or a platform that does not tell.
        assert_eq!(saved_folder(None, Some(&stored)), path("/reported"));
        assert_eq!(saved_folder(None, None), None);
        // Not absolute.
        assert_eq!(saved_folder(path("real"), Some(&stored)), path("/reported"));
        assert_eq!(saved_folder(path(""), Some(&stored)), path("/reported"));
        // A character a layout file refuses.
        assert_eq!(
            saved_folder(path("/re\u{1b}al"), Some(&stored)),
            path("/reported")
        );
        // Longer than a saved folder may be.
        let long = format!("/{}", "a".repeat(crabitty_session_proto::text::PATH_MAX));
        assert_eq!(saved_folder(path(&long), Some(&stored)), path("/reported"));
        assert_eq!(saved_folder(path(&long), None), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_removed_folder_is_not_saved_under_its_marked_name() {
        let stored = PathBuf::from("/reported");
        assert_eq!(
            saved_folder(path("/work/build (deleted)"), Some(&stored)),
            path("/reported")
        );
        assert_eq!(saved_folder(path("/work/build (deleted)"), None), None);
        // The mark is a suffix only.
        assert_eq!(
            saved_folder(path("/work/ (deleted)/src"), Some(&stored)),
            path("/work/ (deleted)/src")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_is_not_utf8_is_not_saved() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let real = PathBuf::from(OsStr::from_bytes(b"/work/\xff\xfe"));
        let stored = PathBuf::from("/reported");
        assert_eq!(
            saved_folder(Some(real.clone()), Some(&stored)),
            path("/reported")
        );
        assert_eq!(saved_folder(Some(real), None), None);
    }
}
