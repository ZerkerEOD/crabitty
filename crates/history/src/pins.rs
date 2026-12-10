//! The audit keys of hosts, pinned in the window instance's data folder
//! (`remotes/<hex>.pin`, as the window writes them).
//!
//! The reading side keeps its pins and the machine names hosts gave in
//! the data folder it is given. A process that is not the window gives it
//! a private folder of its own ([`Staged`]), filled with a copy of the
//! window's pins: a host whose key differs from its pin is read and shown
//! unverified ([`key_changed`]); a host met for the first time is pinned
//! there. [`Staged::commit`] then creates in the window's folder only the
//! pins it does not have: written to a new file of its own and linked
//! into place, which fails when a pin of that name exists, so a pin is
//! never replaced (accepting a changed key stays in the window's History
//! tab). Nothing else is ever written into the window's folder.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crabitty_plugin_audit_log::remote::REMOTES;
use crabitty_plugin_audit_log::{query, remote, runinfo, store};

/// Pins copied at most.
pub const MAX_PINS: usize = 4096;
/// Bytes of a pin file read at most.
pub const MAX_PIN_BYTES: u64 = 256;
/// The extension of a pin file.
pub const PIN_SUFFIX: &str = ".pin";
/// The extension of the file of the machine name a host gave.
pub const NAME_SUFFIX: &str = ".name";

/// "{host}'s audit key changed: its records are shown unverified; accept
/// the new key in the History tab."
pub fn key_changed(host: &str) -> String {
    format!(
        "{}'s audit key changed: its records are shown unverified; accept the new key in the History tab.",
        query::clean(host, remote::MAX_ALIAS)
    )
}

/// Whether `name` is a pin's file name (64 hex digits, `.pin`): nothing
/// else is copied or created.
pub fn pin_name_ok(name: &str) -> bool {
    hex_name(name, PIN_SUFFIX)
}

fn hex_name(name: &str, suffix: &str) -> bool {
    name.strip_suffix(suffix).is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn pin_names(dir: &Path) -> Vec<String> {
    names(dir, PIN_SUFFIX)
}

fn names(dir: &Path, suffix: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<String> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| hex_name(n, suffix))
        .take(MAX_PINS)
        .collect();
    v.sort();
    v
}

fn read_small(p: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let m = std::fs::symlink_metadata(p).ok()?;
    if !m.file_type().is_file() || m.len() > MAX_PIN_BYTES {
        return None;
    }
    let mut b = Vec::new();
    std::fs::File::open(p)
        .ok()?
        .take(MAX_PIN_BYTES)
        .read_to_end(&mut b)
        .ok()?;
    Some(b)
}

/// Creates `dir/name` holding `bytes` unless a file of that name exists;
/// whether it was created. Never replaces anything.
///
/// # Errors
/// The folder or the file could not be written.
pub fn create_new(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<bool> {
    store::private_dir(dir)?;
    let target = dir.join(name);
    if std::fs::symlink_metadata(&target).is_ok() {
        return Ok(false);
    }
    let tmp = dir.join(format!("{name}.{}.new", runinfo::random_id()));
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    // A link fails when the name exists: the one place the pin appears
    // whole, and never over another.
    let r = match std::fs::hard_link(&tmp, &target) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        // A file system without links: created new in place.
        Err(_) => {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                o.mode(0o600);
            }
            match o.open(&target) {
                Ok(mut f) => f
                    .write_all(bytes)
                    .and_then(|()| f.sync_all())
                    .map(|()| true),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e),
            }
        }
    };
    let _ = std::fs::remove_file(&tmp);
    r
}

/// The reading side's own folder, filled with the window's pins (see the
/// module). Removed when dropped.
#[derive(Debug)]
pub struct Staged {
    root: PathBuf,
    window: Option<PathBuf>,
    before: BTreeSet<String>,
}

impl Staged {
    /// A private folder of this process with a copy of the pins of the
    /// window's data folder `window` (none when `None` or when it has
    /// none).
    ///
    /// # Errors
    /// The private folder could not be made.
    pub fn new(window: Option<&Path>) -> std::io::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "{}-history-{}-{}",
            crabitty_brand::DIR_NAME,
            std::process::id(),
            runinfo::random_id()
        ));
        store::private_dir(&root)?;
        let mine = root.join(REMOTES);
        store::private_dir(&mine)?;
        let mut before = BTreeSet::new();
        if let Some(w) = window {
            let theirs = w.join(REMOTES);
            for n in pin_names(&theirs) {
                if let Some(b) = read_small(&theirs.join(&n))
                    && std::fs::write(mine.join(&n), b).is_ok()
                {
                    before.insert(n);
                }
            }
            // The machine names hosts gave (read only: a selector matches
            // this computer's records by them); never written back.
            for n in names(&theirs, NAME_SUFFIX) {
                if let Some(b) = read_small(&theirs.join(&n)) {
                    let _ = std::fs::write(mine.join(&n), b);
                }
            }
        }
        Ok(Self {
            root,
            window: window.map(Path::to_path_buf),
            before,
        })
    }

    /// The folder to give the reading side
    /// ([`crabitty_plugin_audit_log::remote::QueryApi::new`]).
    pub fn data(&self) -> &Path {
        &self.root
    }

    /// Creates in the window's folder the pins made here that it does not
    /// have (never one it has); the names created. Nothing when the
    /// window's data folder does not exist.
    pub fn commit(&self) -> Vec<String> {
        let Some(w) = self.window.as_deref().filter(|w| w.is_dir()) else {
            return Vec::new();
        };
        let mine = self.root.join(REMOTES);
        let theirs = w.join(REMOTES);
        let mut made = Vec::new();
        for n in pin_names(&mine) {
            if self.before.contains(&n) {
                continue;
            }
            let Some(b) = read_small(&mine.join(&n)) else {
                continue;
            };
            if let Ok(true) = create_new(&theirs, &n, &b) {
                made.push(n);
            }
        }
        made
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "history-pins-{tag}-{}-{}",
            std::process::id(),
            runinfo::random_id()
        ))
    }

    #[test]
    fn a_pin_is_created_once_and_never_replaced() {
        // Broken, a second run with another key would overwrite the pin
        // the first one made (or one the window made), and a changed key
        // would be accepted silently.
        let window = temp("window");
        std::fs::create_dir_all(&window).unwrap();
        let name = remote::pin_name("prox1");
        let first = format!("{}\n", "aa".repeat(32));
        {
            let s = Staged::new(Some(&window)).unwrap();
            // The reading side met prox1 for the first time.
            std::fs::write(s.data().join(REMOTES).join(&name), &first).unwrap();
            assert_eq!(s.commit(), vec![name.clone()]);
        }
        let pinned = window.join(REMOTES).join(&name);
        assert_eq!(std::fs::read_to_string(&pinned).unwrap(), first);
        {
            let s = Staged::new(Some(&window)).unwrap();
            // The copy is there for the reading side to compare with.
            assert_eq!(
                std::fs::read_to_string(s.data().join(REMOTES).join(&name)).unwrap(),
                first
            );
            // Another key in this process's copy: never carried over.
            std::fs::write(
                s.data().join(REMOTES).join(&name),
                format!("{}\n", "bb".repeat(32)),
            )
            .unwrap();
            assert!(s.commit().is_empty());
        }
        assert_eq!(std::fs::read_to_string(&pinned).unwrap(), first);
        // Made directly, a name that exists is refused.
        assert!(!create_new(&window.join(REMOTES), &name, b"x").unwrap());
        assert_eq!(std::fs::read_to_string(&pinned).unwrap(), first);
        // No temporary file is left beside the pins.
        let left: Vec<String> = std::fs::read_dir(window.join(REMOTES))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        assert_eq!(left, vec![name]);
        let _ = std::fs::remove_dir_all(&window);
    }

    #[test]
    fn nothing_is_written_for_a_window_folder_that_does_not_exist() {
        // Broken, a reader would create the window's data folder (a write
        // into a log's place that nothing asked for).
        let window = temp("absent");
        let s = Staged::new(Some(&window)).unwrap();
        std::fs::write(
            s.data().join(REMOTES).join(remote::pin_name("h")),
            "00".repeat(32),
        )
        .unwrap();
        assert!(s.commit().is_empty());
        assert!(!window.exists());
        let root = s.data().to_path_buf();
        drop(s);
        assert!(!root.exists(), "the private folder is removed");
    }

    #[test]
    fn only_pin_files_are_copied() {
        // Broken, a hostile file in the window's pin folder (a link, a
        // name that is no pin, a large file) would be copied or followed.
        let window = temp("hostile");
        let r = window.join(REMOTES);
        std::fs::create_dir_all(&r).unwrap();
        std::fs::write(r.join("notes.txt"), "x").unwrap();
        std::fs::write(r.join(format!("{}.pin", "ab".repeat(32))), vec![b'a'; 4096]).unwrap();
        let ok = format!("{}.pin", "cd".repeat(32));
        std::fs::write(r.join(&ok), "ee").unwrap();
        let s = Staged::new(Some(&window)).unwrap();
        let mut got: Vec<String> = std::fs::read_dir(s.data().join(REMOTES))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        got.sort();
        assert_eq!(got, vec![ok]);
        assert!(pin_name_ok(&remote::pin_name("any")));
        assert!(!pin_name_ok("../x.pin"));
        let _ = std::fs::remove_dir_all(&window);
    }
}
