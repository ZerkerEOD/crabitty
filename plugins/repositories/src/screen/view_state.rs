//! What the screen remembers between runs: pins, hidden rows, the sort,
//! tree or list, open groups, the detail side and the row under the cursor.
//! Kept in `state-1.json` in the plugin's state folder, readable by the
//! person only. A file that cannot be understood is ignored.

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The file's name in the state folder.
pub const FILE: &str = "state-1.json";
/// The version written into the file.
const VERSION: u32 = 1;
/// Largest file read.
const MAX_FILE: u64 = 1 << 20;
/// Most entries kept of each list.
const MAX_ENTRIES: usize = 4096;

/// How rows are ordered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sort {
    /// The newest use first.
    #[default]
    LastUsed,
    /// The most changes first.
    Changes,
    /// By name.
    Name,
}

impl Sort {
    /// The next one (`s`).
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::LastUsed => Self::Changes,
            Self::Changes => Self::Name,
            Self::Name => Self::LastUsed,
        }
    }

    /// Its name in a sentence.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::LastUsed => "last used",
            Self::Changes => "changes",
            Self::Name => "name",
        }
    }
}

/// What is remembered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewState {
    /// Rows pinned to the top, in the order they were pinned.
    pub pins: Vec<PathBuf>,
    /// Rows not shown.
    pub hidden: Vec<PathBuf>,
    /// The order.
    pub sort: Sort,
    /// A flat list in place of the tree.
    pub flat: bool,
    /// Groups the person opened or closed; the others have their default.
    pub open: BTreeMap<PathBuf, bool>,
    /// The detail side is shown where there is room.
    pub detail: bool,
    /// The row under the cursor.
    pub cursor: Option<PathBuf>,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            pins: Vec::new(),
            hidden: Vec::new(),
            sort: Sort::default(),
            flat: false,
            open: BTreeMap::new(),
            detail: true,
            cursor: None,
        }
    }
}

/// The file. Paths that are not Unicode are not kept: JSON has no form for
/// them that another program would read back as the same path.
#[derive(Serialize, Deserialize)]
struct Kept {
    v: u32,
    #[serde(default)]
    pins: Vec<String>,
    #[serde(default)]
    hidden: Vec<String>,
    #[serde(default)]
    sort: Sort,
    #[serde(default)]
    flat: bool,
    #[serde(default)]
    open: BTreeMap<String, bool>,
    #[serde(default = "yes")]
    detail: bool,
    #[serde(default)]
    cursor: Option<String>,
}

fn yes() -> bool {
    true
}

impl ViewState {
    /// Reads `file`; the default when it is not there or not understood.
    #[must_use]
    pub fn load(file: &Path) -> Self {
        read(file).unwrap_or_default()
    }

    /// Writes `file` whole: a new file beside it, then a rename.
    ///
    /// # Errors
    /// The folder cannot be made or the file not written.
    pub fn save(&self, file: &Path) -> io::Result<()> {
        let texts = |v: &[PathBuf]| -> Vec<String> {
            v.iter()
                .filter_map(|p| p.to_str().map(str::to_owned))
                .take(MAX_ENTRIES)
                .collect()
        };
        let kept = Kept {
            v: VERSION,
            pins: texts(&self.pins),
            hidden: texts(&self.hidden),
            sort: self.sort,
            flat: self.flat,
            open: self
                .open
                .iter()
                .filter_map(|(p, o)| p.to_str().map(|p| (p.to_owned(), *o)))
                .take(MAX_ENTRIES)
                .collect(),
            detail: self.detail,
            cursor: self
                .cursor
                .as_ref()
                .and_then(|p| p.to_str())
                .map(str::to_owned),
        };
        let body = serde_json::to_vec(&kept).map_err(io::Error::other)?;
        let folder = file
            .parent()
            .ok_or_else(|| io::Error::other("no folder for the file"))?;
        make_folder(folder)?;
        let fresh = folder.join(format!("{FILE}.{}.new", std::process::id()));
        // One left by a run that was killed while it wrote.
        let _ = std::fs::remove_file(&fresh);
        let written = write_private(&fresh, &body).and_then(|()| std::fs::rename(&fresh, file));
        if written.is_err() {
            let _ = std::fs::remove_file(&fresh);
        }
        written
    }
}

fn read(file: &Path) -> Option<ViewState> {
    let mut body = Vec::new();
    std::fs::File::open(file)
        .ok()?
        .take(MAX_FILE + 1)
        .read_to_end(&mut body)
        .ok()?;
    if body.len() as u64 > MAX_FILE {
        return None;
    }
    parse(&body)
}

/// Understands the file's bytes.
#[must_use]
pub fn parse(body: &[u8]) -> Option<ViewState> {
    let kept: Kept = serde_json::from_slice(body).ok()?;
    if kept.v != VERSION {
        return None;
    }
    let paths = |v: Vec<String>| -> Vec<PathBuf> {
        v.into_iter().take(MAX_ENTRIES).map(PathBuf::from).collect()
    };
    Some(ViewState {
        pins: paths(kept.pins),
        hidden: paths(kept.hidden),
        sort: kept.sort,
        flat: kept.flat,
        open: kept
            .open
            .into_iter()
            .take(MAX_ENTRIES)
            .map(|(p, o)| (PathBuf::from(p), o))
            .collect(),
        detail: kept.detail,
        cursor: kept.cursor.map(PathBuf::from),
    })
}

/// Makes a folder only the person can enter (one that is there already
/// keeps its rights).
///
/// # Errors
/// It cannot be made.
pub fn make_folder(folder: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(folder)
}

/// Writes a new file only the person can read; one that exists (a link
/// too) is refused.
///
/// # Errors
/// It exists or cannot be written.
pub fn write_private(file: &Path, body: &[u8]) -> io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    let mut f = o.open(file)?;
    f.write_all(body)?;
    f.sync_all()
}
