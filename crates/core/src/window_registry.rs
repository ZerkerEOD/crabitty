//! The window registry (`docs/specs/window-restore.md` section 2): what
//! each process that shows windows writes down about them, so that a later
//! start can bring them back.
//!
//! One document per process: its windows in opening order, and for each
//! plain window its tabs, splits and the folder of every pane. A record
//! never holds a command line, a program name, a title, an environment or
//! any screen content; [`validate`] refuses a document that carries one,
//! both before a write and after a read.
//!
//! This file holds the document, its encoding and its checks, which are
//! the same on every platform. [`store`] holds the files (Linux, macOS and
//! Windows): the private folder, the lock of a running process, the atomic
//! write and the scan for records whose process is gone. [`recorder`] is
//! what the windows feed.
//!
//! A file that fails a check is refused and deleted, never repaired: it
//! holds folder paths. Opening windows from a record is not done here.

use std::fmt;

use crabitty_session_proto::Limits;
use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::layout::{LayoutDoc, Progress};
use crabitty_session_proto::text;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

pub mod fuzz;
pub mod recorder;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod store;

pub use recorder::{
    FolderProbe, Mark, PaneSnapshot, Recorder, Recording, SnapshotKind, WindowSnapshot,
};

/// The first eight bytes of a record file.
pub const MAGIC: [u8; 8] = *b"WINDOWRG";
/// The format version this build writes. Version 2 added
/// [`Document::quit`]; version 3 has a Hyprland window's state from the
/// desktop's own word, not from the toolkit's.
pub const VERSION: u32 = 3;
/// The format version before [`VERSION`], still read: the same body, but
/// a window's state is the toolkit's, which on Hyprland says maximised for
/// every window. Such a state is read as normal there.
pub const VERSION_TOOLKIT_STATE: u32 = 2;
/// The older format version this build still reads: a record of it holds
/// no mark of how its process ended, and reads as one whose process did
/// not quit.
pub const VERSION_NO_MARK: u32 = 1;
/// Magic, version, body length and check sum.
pub const HEADER_LEN: usize = 8 + 4 + 4 + 32;
/// The largest record file read or written.
pub const MAX_FILE_BYTES: usize = 1 << 20;
/// Windows in one record.
pub const MAX_WINDOWS: usize = 64;
/// Panes in one record, over all its windows.
pub const MAX_PANES: usize = 1024;
/// The longest folder, in bytes.
pub const MAX_FOLDER_BYTES: usize = 4096;
/// The longest window, session or host name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;
/// The longest workspace or monitor name, in bytes.
pub const MAX_PLACE_BYTES: usize = 128;
/// The longest profile name, in bytes (as the command line allows).
pub const MAX_PROFILE_BYTES: usize = crate::launch::MAX_PROFILE_BYTES;
/// Older records one record can name as restored.
pub const MAX_ADOPTED: usize = 64;
/// A record older than this is deleted unrestored (30 days).
pub const MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// The largest width or height of a window in pixels a record holds.
pub const MAX_PIXELS: u32 = 65_535;

/// Why a record was refused. Carries no content of the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The bytes are not a record this build accepts; the word says which
    /// check failed.
    Malformed(&'static str),
    /// A record of a newer format version (the number). It is left for a
    /// newer build to read.
    Newer(u32),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "a window record was refused: {why}"),
            Self::Newer(v) => write!(
                f,
                "a window record of format version {v} is newer than this build reads"
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// The name of one process's record: 16 random bytes chosen at start.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InstanceId(pub [u8; 16]);

impl InstanceId {
    /// A fresh id from the operating system's random source.
    pub fn random() -> std::io::Result<Self> {
        let mut b = [0u8; 16];
        getrandom::getrandom(&mut b).map_err(|_| std::io::Error::other("no random bytes"))?;
        Ok(Self(b))
    }

    /// The id as 32 lower-case hexadecimal digits (the file name's stem).
    #[must_use]
    pub fn to_hex(&self) -> String {
        use fmt::Write as _;
        let mut s = String::with_capacity(32);
        for b in self.0 {
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    /// The id from exactly 32 lower-case hexadecimal digits.
    #[must_use]
    pub fn from_hex(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 32 {
            return None;
        }
        let digit = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        let mut out = [0u8; 16];
        for (o, pair) in out.iter_mut().zip(b.as_chunks::<2>().0) {
            *o = digit(pair[0])? << 4 | digit(pair[1])?;
        }
        Some(Self(out))
    }
}

impl fmt::Debug for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InstanceId({})", self.to_hex())
    }
}

/// What one process recorded about its windows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    /// This process's id; also the file name.
    pub instance: InstanceId,
    /// Wall-clock time of the write, in milliseconds since the Unix epoch.
    pub written_ms: u64,
    /// Records of earlier processes whose windows this process brought
    /// back. A record named here is never offered again.
    #[serde(deserialize_with = "adopted_seq")]
    pub adopted: Vec<InstanceId>,
    /// How many times bringing this record back has started.
    pub attempts: u32,
    /// The windows, in opening order.
    #[serde(deserialize_with = "windows_seq")]
    pub windows: Vec<WindowRecord>,
    /// The owner chose Quit: the windows were written at that moment and
    /// kept. `false` for every other end (a crash, a kill, a logout, a
    /// restart, a lost display), which leaves the record as it was last
    /// written, and for a process that still runs.
    pub quit: bool,
}

/// A record of format version 1: a [`Document`] without its last field.
#[derive(Serialize, Deserialize)]
struct DocumentNoMark {
    instance: InstanceId,
    written_ms: u64,
    #[serde(deserialize_with = "adopted_seq")]
    adopted: Vec<InstanceId>,
    attempts: u32,
    #[serde(deserialize_with = "windows_seq")]
    windows: Vec<WindowRecord>,
}

impl From<DocumentNoMark> for Document {
    fn from(d: DocumentNoMark) -> Self {
        Self {
            instance: d.instance,
            written_ms: d.written_ms,
            adopted: d.adopted,
            attempts: d.attempts,
            windows: d.windows,
            quit: false,
        }
    }
}

/// One window of a record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRecord {
    /// Stacking order as far as the shell knows it: a number that grows
    /// each time a window takes the focus.
    pub order: u64,
    /// This window had the focus at the write.
    pub focused: bool,
    /// What the window showed.
    pub kind: WindowKind,
    /// Width in cells, 1 to 4096.
    pub cols: u16,
    /// Height in cells, 1 to 4096.
    pub rows: u16,
    /// Normal, maximised or full screen.
    pub state: WindowState,
    /// The monitor, when one is known.
    pub monitor: Option<MonitorRecord>,
    /// The workspace, when the desktop tells.
    pub workspace: Option<WorkspaceRecord>,
    /// Floating (not tiled), when the desktop tells.
    pub floating: Option<bool>,
    /// Position in the desktop's own coordinates, when it tells.
    pub position: Option<(i32, i32)>,
    /// Size in pixels, when the desktop tells.
    pub pixel_size: Option<(u32, u32)>,
    /// Which desktop wrote the placement fields above; another desktop
    /// ignores them.
    pub desktop: Option<Desktop>,
}

/// What a window showed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowKind {
    /// A plain window: its programs ran in this process.
    Plain {
        /// The window's name.
        name: String,
        /// Tabs and splits. Its per-pane facts hold the pane id, the
        /// incarnation and the profile and nothing else.
        layout: LayoutDoc,
        /// One record per pane of `layout`, in the order of its facts.
        #[serde(deserialize_with = "panes_seq")]
        panes: Vec<PaneRecord>,
    },
    /// A window on a session of the local daemon, which saves the
    /// session's tabs, splits and folders itself.
    Session {
        /// The session's name.
        name: String,
        /// The window was attached without the right to type.
        read_only: bool,
        /// The window had its own active tab and focus.
        independent: bool,
    },
    /// A window on a session of another host. Never brought back; kept so
    /// that a summary can name it.
    Remote {
        /// The host as the user names it.
        host: String,
        /// The session's name.
        name: String,
    },
    /// A window on a tmux session. Never brought back.
    Tmux {
        /// The tmux session's name.
        name: String,
    },
    /// A window that was a session of the local daemon only because new
    /// windows are kept running (`[sessiond] default_persistent`): the
    /// session's name and what tells that session from every other, to
    /// attach to it again while it lives, and what a plain window records,
    /// to build the window again when it is gone. The last variant, so
    /// that every record written before it reads as it did.
    ///
    /// No released build has written this variant yet, so its fields may
    /// still change shape (as `stamp` was added): a record of an earlier
    /// shape fails to read and is deleted, as any record that fails a
    /// check is.
    DefaultSession {
        /// The session's name.
        session: String,
        /// The session's id and when it was made, when the window knew
        /// them at the write. Names repeat (the service numbers them again
        /// after a restart): a record without its stamp is never attached
        /// as the window's own, only built again from `layout`.
        stamp: Option<SessionStamp>,
        /// The window's name.
        name: String,
        /// Tabs and splits, as for [`WindowKind::Plain`].
        layout: LayoutDoc,
        /// One record per pane of `layout`, in the order of its facts.
        #[serde(deserialize_with = "panes_seq")]
        panes: Vec<PaneRecord>,
    },
}

/// What tells one session of the local service from every other for good:
/// its id and when the service made it (`SessionInfo::created_ms`, which a
/// saved session keeps). A name says neither: after a restart of the
/// service the first new session takes the name and the id an older one
/// had, but never also its time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionStamp {
    /// The session's id.
    pub id: u64,
    /// When it was made (the service's clock, ms since the Unix epoch).
    pub created_ms: u64,
}

impl SessionStamp {
    /// Whether `info` is the session this stamp names: the same id and
    /// the same time of making (the name is the caller's to compare).
    #[must_use]
    pub fn names(&self, info: &crabitty_session_proto::msg::SessionInfo) -> bool {
        info.id.0 == self.id && info.created_ms == self.created_ms
    }
}

/// One pane of a plain window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRecord {
    /// The pane's id in the window's layout document.
    pub pane: u64,
    /// The profile it was started with.
    pub profile: Option<String>,
    /// The folder its program was in at the write.
    pub folder: Option<String>,
    /// The pane was started with an explicit command, which is not
    /// recorded and so cannot be started again.
    pub custom_program: bool,
}

/// A window's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowState {
    /// Neither of the others.
    #[default]
    Normal,
    /// Maximised.
    Maximized,
    /// Full screen.
    Fullscreen,
}

/// A monitor as the toolkit names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorRecord {
    /// The connector, such as `DP-1`.
    pub connector: String,
    /// The toolkit's description of the monitor; may be empty. Shown to
    /// the user only, never sent to a desktop.
    pub description: String,
}

/// A workspace as the desktop names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    /// The workspace's name.
    pub name: String,
    /// Its number, where the desktop has one (1 or more).
    pub number: Option<i32>,
}

/// The desktop whose adapter read a window's placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Desktop {
    /// Hyprland.
    Hyprland,
    /// sway.
    Sway,
    /// i3.
    I3,
    /// Another X11 window manager.
    X11,
    /// KDE on Wayland.
    Kde,
    /// GNOME on Wayland.
    Gnome,
    /// macOS: the window server, read through AppKit. The position is the
    /// window's bottom left corner and the size its frame, in points of
    /// the screen coordinates AppKit uses (origin at the bottom left of
    /// the main screen).
    Macos,
    /// Windows: the window's frame as the window manager has it, in
    /// physical pixels of the virtual screen (the process is Per-Monitor
    /// v2 aware). The position is the frame's top left corner, counted
    /// from the top left corner of the primary monitor, and the size the
    /// frame's width and height. The last variant, so that every record
    /// written before it reads as it did.
    Windows,
}

impl WindowRecord {
    /// A record with the given content and size, in the normal state, not
    /// focused and with no placement.
    #[must_use]
    pub fn new(kind: WindowKind, cols: u16, rows: u16) -> Self {
        Self {
            order: 0,
            focused: false,
            kind,
            cols,
            rows,
            state: WindowState::Normal,
            monitor: None,
            workspace: None,
            floating: None,
            position: None,
            pixel_size: None,
            desktop: None,
        }
    }
}

// ------------------------------------------------------------ bounded lists

/// Reads a list of at most `cap` entries; a longer one is refused while
/// decoding, before its entries are allocated.
struct Capped<T> {
    cap: usize,
    of: std::marker::PhantomData<T>,
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for Capped<T> {
    type Value = Vec<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a list of at most {} entries", self.cap)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
        use serde::de::Error as _;
        if seq.size_hint().is_some_and(|n| n > self.cap) {
            return Err(A::Error::custom("too many entries"));
        }
        let mut out = Vec::new();
        while let Some(x) = seq.next_element()? {
            if out.len() == self.cap {
                return Err(A::Error::custom("too many entries"));
            }
            out.push(x);
        }
        Ok(out)
    }
}

fn capped<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
    cap: usize,
) -> Result<Vec<T>, D::Error> {
    d.deserialize_seq(Capped {
        cap,
        of: std::marker::PhantomData,
    })
}

fn adopted_seq<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<InstanceId>, D::Error> {
    capped(d, MAX_ADOPTED)
}

fn windows_seq<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<WindowRecord>, D::Error> {
    capped(d, MAX_WINDOWS)
}

fn panes_seq<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PaneRecord>, D::Error> {
    capped(d, MAX_PANES)
}

// ------------------------------------------------------------------ checks

/// Whether `name` may be a window, session or host name in a record: 1 to
/// 64 bytes of letters, digits, `.`, `_` and `-` (the rule of a window's
/// name).
#[must_use]
pub fn name_ok(name: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `name` may be a workspace's name or a monitor's connector in a
/// record: 1 to 128 bytes of letters, digits and `_ . : + -`. Such a name
/// can be sent to a desktop as part of a command.
#[must_use]
pub fn place_name_ok(name: &str) -> bool {
    (1..=MAX_PLACE_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'+' | b'-'))
}

/// Whether `folder` may be a pane's folder in a record: absolute (on
/// Windows also with a drive, `C:\Users\u`), at most 4096 bytes, with no
/// control or format character.
#[must_use]
pub fn folder_ok(folder: &str) -> bool {
    let absolute =
        folder.starts_with('/') || (cfg!(windows) && std::path::Path::new(folder).is_absolute());
    absolute && text::is_clean(folder, MAX_FOLDER_BYTES)
}

const fn bad(why: &'static str) -> Refusal {
    Refusal::Malformed(why)
}

fn check_plain(
    name: &str,
    layout: &LayoutDoc,
    panes: &[PaneRecord],
    cols: u16,
    rows: u16,
) -> Result<(), Refusal> {
    if !name_ok(name) {
        return Err(bad("a window name"));
    }
    layout
        .validate(&Limits::default())
        .map_err(|_| bad("a layout"))?;
    // The parts of the document a session's daemon fills are fixed here,
    // so that equal windows give equal bytes.
    if layout.name != name
        || layout.cols != cols
        || layout.rows != rows
        || layout.rev != 0
        || layout.daemon_now_ms != 0
        || layout.session != wire::SessionId(0)
        || layout.policy != SizePolicy::default()
    {
        return Err(bad("a layout header"));
    }
    // A parked pane has a title and belongs to a running program.
    if !layout.tray.is_empty() {
        return Err(bad("a parked pane"));
    }
    for t in &layout.tabs {
        if !t.history.is_empty() || t.bell || t.activity || t.progress != Progress::None {
            return Err(bad("a tab's passing state"));
        }
    }
    if layout.panes.len() != panes.len() {
        return Err(bad("the pane records"));
    }
    for (f, p) in layout.panes.iter().zip(panes) {
        if f.pane.0 != p.pane || f.profile != p.profile {
            return Err(bad("the pane records"));
        }
        // Nothing about the program a pane ran is recorded.
        if !f.program.is_empty()
            || f.integrated
            || f.exited.is_some()
            || f.command_since_ms.is_some()
            || f.program_running.is_some()
            || f.monitor_activity
            || f.monitor_silence_s != 0
        {
            return Err(bad("a pane's program facts"));
        }
        if p.profile
            .as_deref()
            .is_some_and(|s| s.is_empty() || !text::is_clean(s, MAX_PROFILE_BYTES))
        {
            return Err(bad("a profile name"));
        }
        if p.folder.as_deref().is_some_and(|s| !folder_ok(s)) {
            return Err(bad("a folder"));
        }
    }
    Ok(())
}

fn check_window(w: &WindowRecord) -> Result<(), Refusal> {
    if !(1..=4096).contains(&w.cols) || !(1..=4096).contains(&w.rows) {
        return Err(bad("a window size"));
    }
    match &w.kind {
        WindowKind::Plain {
            name,
            layout,
            panes,
        } => check_plain(name, layout, panes, w.cols, w.rows)?,
        WindowKind::DefaultSession {
            session,
            name,
            layout,
            panes,
            ..
        } => {
            if !name_ok(session) {
                return Err(bad("a session name"));
            }
            check_plain(name, layout, panes, w.cols, w.rows)?;
        }
        WindowKind::Session { name, .. } | WindowKind::Tmux { name } => {
            if !name_ok(name) {
                return Err(bad("a session name"));
            }
        }
        WindowKind::Remote { host, name } => {
            if !name_ok(host) || !name_ok(name) {
                return Err(bad("a session name"));
            }
        }
    }
    if let Some(m) = &w.monitor
        && (!place_name_ok(&m.connector) || !text::is_clean(&m.description, MAX_PLACE_BYTES))
    {
        return Err(bad("a monitor name"));
    }
    if let Some(ws) = &w.workspace
        && (!place_name_ok(&ws.name) || ws.number.is_some_and(|n| n < 1))
    {
        return Err(bad("a workspace name"));
    }
    if let Some((width, height)) = w.pixel_size
        && (!(1..=MAX_PIXELS).contains(&width) || !(1..=MAX_PIXELS).contains(&height))
    {
        return Err(bad("a pixel size"));
    }
    let placed = w.workspace.is_some()
        || w.floating.is_some()
        || w.position.is_some()
        || w.pixel_size.is_some();
    if placed && w.desktop.is_none() {
        return Err(bad("a placement without its desktop"));
    }
    Ok(())
}

/// Checks every bound and rule of a document: at most 64 windows and 1024
/// panes, sizes of 1 to 4096 cells, names, folders and place names within
/// their rules, a well-formed layout for every plain window, and nothing
/// about a pane's program anywhere.
pub fn validate(doc: &Document) -> Result<(), Refusal> {
    if doc.adopted.len() > MAX_ADOPTED {
        return Err(bad("too many restored records"));
    }
    for (i, a) in doc.adopted.iter().enumerate() {
        if *a == doc.instance || doc.adopted[..i].contains(a) {
            return Err(bad("the restored records"));
        }
    }
    if doc.windows.len() > MAX_WINDOWS {
        return Err(bad("too many windows"));
    }
    let mut panes = 0usize;
    let mut focused = 0usize;
    for w in &doc.windows {
        check_window(w)?;
        if let WindowKind::Plain { panes: p, .. } | WindowKind::DefaultSession { panes: p, .. } =
            &w.kind
        {
            panes += p.len();
        }
        focused += usize::from(w.focused);
    }
    if panes > MAX_PANES {
        return Err(bad("too many panes"));
    }
    if focused > 1 {
        return Err(bad("two focused windows"));
    }
    Ok(())
}

// ---------------------------------------------------------------- encoding

/// The bytes of a record file for `doc`: the header and the body. Refuses
/// a document that [`validate`] refuses or that is larger than 1 MiB.
pub fn encode(doc: &Document) -> Result<Vec<u8>, Refusal> {
    validate(doc)?;
    let body = postcard::to_allocvec(doc).map_err(|_| bad("not encodable"))?;
    frame(&body)
}

fn frame(body: &[u8]) -> Result<Vec<u8>, Refusal> {
    frame_as(VERSION, body)
}

/// The header for `body` as format `version`, then the body.
fn frame_as(version: u32, body: &[u8]) -> Result<Vec<u8>, Refusal> {
    if body.len() > MAX_FILE_BYTES - HEADER_LEN {
        return Err(bad("too large"));
    }
    let len = u32::try_from(body.len()).map_err(|_| bad("too large"))?;
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&Sha256::digest(body));
    out.extend_from_slice(body);
    Ok(out)
}

/// Reads a record file's bytes: size, magic, version, length, check sum,
/// an exact decode with nothing left over, then [`validate`]. A record of
/// [`VERSION`] that it accepts encodes back to the same bytes; one of
/// [`VERSION_NO_MARK`] is read as a record without the mark of a quit,
/// and its body encodes back to the same bytes in that version's form.
pub fn decode(bytes: &[u8]) -> Result<Document, Refusal> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(bad("too large"));
    }
    let Some((header, body)) = bytes.split_at_checked(HEADER_LEN) else {
        return Err(bad("too short"));
    };
    if header[..8] != MAGIC {
        return Err(bad("the magic"));
    }
    let word = |at: usize| {
        let mut b = [0u8; 4];
        b.copy_from_slice(&header[at..at + 4]);
        u32::from_le_bytes(b)
    };
    let version = match word(8) {
        v @ (VERSION | VERSION_TOOLKIT_STATE | VERSION_NO_MARK) => v,
        0 => return Err(bad("the version")),
        newer => return Err(Refusal::Newer(newer)),
    };
    let len = word(12) as usize;
    if len < body.len() {
        return Err(bad("bytes left over"));
    }
    if len > body.len() {
        return Err(bad("cut short"));
    }
    if header[16..] != Sha256::digest(body)[..] {
        return Err(bad("the check sum"));
    }
    let (mut doc, again) = if version == VERSION || version == VERSION_TOOLKIT_STATE {
        let doc = exact::<Document>(body)?;
        let again = postcard::to_allocvec(&doc);
        (doc, again)
    } else {
        let old = exact::<DocumentNoMark>(body)?;
        let again = postcard::to_allocvec(&old);
        (Document::from(old), again)
    };
    validate(&doc)?;
    // A number can be written in more than one way; only the shortest is
    // what a build writes.
    if again.map_err(|_| bad("the body"))? != body {
        return Err(bad("not in the written form"));
    }
    if version != VERSION {
        toolkit_state_read_as_normal(&mut doc);
    }
    Ok(doc)
}

/// In a record of a version before [`VERSION`], a Hyprland window's
/// maximised state came from the toolkit, to which Hyprland says that
/// every window is maximised: it means nothing and is read as normal. Full
/// screen is the toolkit's word there too, and is right.
fn toolkit_state_read_as_normal(doc: &mut Document) {
    for w in &mut doc.windows {
        if w.desktop == Some(Desktop::Hyprland) && w.state == WindowState::Maximized {
            w.state = WindowState::Normal;
        }
    }
}

/// The whole of `body` as one `T`, with nothing left over.
fn exact<'de, T: Deserialize<'de>>(body: &'de [u8]) -> Result<T, Refusal> {
    let (value, rest) = postcard::take_from_bytes::<T>(body).map_err(|_| bad("the body"))?;
    if !rest.is_empty() {
        return Err(bad("bytes left over"));
    }
    Ok(value)
}

/// Wall-clock time in milliseconds since the Unix epoch.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests;
