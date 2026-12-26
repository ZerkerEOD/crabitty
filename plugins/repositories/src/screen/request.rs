//! What the screen hands its guardian when something is to run here: one
//! small file in the plugin's state folder, made for this run, readable by
//! the person only and removed as soon as it is read.

use std::ffi::OsString;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::view_state::{make_folder, write_private};

/// Largest request read.
const MAX_REQUEST: u64 = 1 << 20;

/// Where the screen comes back to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Back {
    /// The row under the cursor.
    pub row: Option<OsString>,
    /// The words of the find field.
    pub find: String,
    /// Only with changes.
    pub changes: bool,
    /// Only with commits not pushed.
    pub not_pushed: bool,
    /// Only with agent runs.
    pub agents: bool,
    /// Hidden rows were shown.
    pub show_hidden: bool,
    /// What to tell the person first (the guardian fills it when the
    /// program did not start or failed).
    pub note: Option<String>,
}

/// One program to run on the clean terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Its full path.
    pub program: OsString,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// The folder it runs in.
    pub dir: OsString,
    /// What it is called in a sentence.
    pub label: String,
    /// It is a shell: its exit code is that of the last command typed and
    /// says nothing about the shell.
    pub shell: bool,
    /// Where the screen comes back to.
    pub back: Back,
}

impl Request {
    /// Writes it to `file`, which must not exist.
    ///
    /// # Errors
    /// It cannot be written.
    pub fn write(&self, file: &Path) -> io::Result<()> {
        let body = serde_json::to_vec(self).map_err(io::Error::other)?;
        write_private(file, &body)
    }

    /// Reads `file` and removes it, understood or not.
    ///
    /// # Errors
    /// It is not there, is no ordinary file, or is not understood.
    pub fn take(file: &Path) -> io::Result<Self> {
        let read = (|| {
            if !std::fs::symlink_metadata(file)?.is_file() {
                return Err(io::Error::other("not an ordinary file"));
            }
            let mut body = Vec::new();
            std::fs::File::open(file)?
                .take(MAX_REQUEST)
                .read_to_end(&mut body)?;
            serde_json::from_slice(&body).map_err(io::Error::other)
        })();
        let _ = std::fs::remove_file(file);
        read
    }
}

/// A name for this run's request in `folder`, which is made when it is not
/// there.
///
/// # Errors
/// The folder cannot be made.
pub fn place_in(folder: &Path) -> io::Result<PathBuf> {
    make_folder(folder)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(folder.join(format!("here-{}-{nanos}.json", std::process::id())))
}
