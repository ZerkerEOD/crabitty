//! The window's side of the session daemon's hand-over endpoint
//! (`docs/specs/window-handover.md` 4, 5): the
//! [`HandoverConnector`](crabitty_core::session::handover::HandoverConnector)
//! the core uses when a plain window gives its running programs to the
//! local daemon. Linux, macOS and Windows; the GUI executable installs it
//! on Linux and macOS, and the Windows window compiles this same file
//! beside the connector (it cannot link this crate) and installs it with
//! [`install`].
//!
//! What differs by system is the endpoint and what names a pane's
//! program. Linux and macOS: a Unix socket of this user beside the
//! daemon's, whose peer must be this user; a pane's master travels as a
//! descriptor, with the program's pidfd (Linux, a `Pane` frame) or its
//! start time (macOS, a `PaneAt` frame). Windows: a named pipe of this
//! user beside the daemon's, whose server must be this user at this
//! integrity level; a pane travels as a claim on the pane host that keeps
//! it (a `PaneHosted` frame), armed before it is sent, and no handle
//! crosses the pipe.
//!
//! The GUI must not link the daemon's crate (`just session-guards`), so
//! [`wire`] is this side's own copy of the endpoint's frames. The copy is
//! held to the daemon's by `tests/handover.rs`: the same version and
//! magic, every kind of frame encoded here decodes there and the reverse,
//! and whole hand-overs against a daemon.
//!
//! Every call here may block and runs on the core's hand-over thread,
//! never on the UI thread.

#[cfg(unix)]
use std::io::Read;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::AsFd as _;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::Waker;
use crabitty_core::session::handover::{
    Bound, HandoverChannel, HandoverConnector, HandoverError, PaneOffer, PaneStart, Query, Refusal,
    Reserve, Reserved,
};
use crabitty_core::session::{AttachTarget, Role, SessionConnector, SessionLink, ViewMode};
use crabitty_session_proto::layout::LayoutDoc;
use zeroize::Zeroizing;

// `super`, not `crate`: the Windows window compiles this file as a
// sibling of its own copy of the connector.
use super::connector::Connector;

/// What travels with a frame beside its bytes: descriptors on Unix.
#[cfg(unix)]
type Fd<'a> = std::os::fd::BorrowedFd<'a>;
/// Windows: nothing travels beside the bytes (a pane carries a claim on
/// its host in its frame), so every list of these is empty.
#[cfg(windows)]
type Fd<'a> = std::marker::PhantomData<&'a ()>;

/// How long one step of the daemon may take before the window gives up
/// (the daemon's own wait for a step is as long).
pub const STEP_WAIT: Duration = Duration::from_secs(30);
/// How long the daemon may take to say whether it runs a session.
pub const QUERY_WAIT: Duration = Duration::from_secs(5);
/// How long the window waits for the daemon's last words after a failed
/// send.
const LAST_WORDS_WAIT: Duration = Duration::from_secs(1);
/// Windows, when no watch on the daemon's process could be had: how long
/// after the first unanswered question the daemon is taken as gone (so the
/// window's programs were not moved, and its panes resume). Twice the
/// daemon's own wait for a step: a daemon that still runs has given up on
/// the transfer by then.
#[cfg(windows)]
const UNWATCHED_BOUND: Duration = Duration::from_secs(2 * STEP_WAIT.as_secs());

/// The frames of the endpoint as this side reads and writes them: `len:
/// u32` little-endian, then one [`Msg`](wire::Msg) in postcard with
/// nothing after it. A `Pane` frame of a running program carries two
/// descriptors (the PTY master, then the pidfd), a `PaneAt` frame of a
/// running program one (the PTY master); no other frame carries any (a
/// `PaneHosted` frame carries a claim on the pane's host instead).
pub mod wire {
    use crabitty_session_proto::layout::LayoutDoc;
    use serde::{Deserialize, Serialize};
    use zeroize::{Zeroize, Zeroizing};

    /// First bytes of a hello on this endpoint.
    pub const MAGIC: [u8; 8] = *b"CRBTADP\0";
    /// This build's version of the endpoint.
    pub const VERSION: u32 = 1;
    /// The largest `Pane` frame.
    pub const MAX_FRAME: usize = 512 << 20;
    /// The largest frame of a kind without a larger cap of its own.
    pub const MAX_SMALL_FRAME: usize = 64 << 10;
    /// The largest `Session` frame.
    pub const MAX_SESSION_FRAME: usize = 4 << 20;
    /// The most unwritten input one pane may bring.
    pub const MAX_PENDING_INPUT: usize = 16 << 20;
    /// Bytes of one text.
    pub const MAX_TEXT: usize = 4096;
    /// Tabs in one window.
    pub const MAX_TABS: usize = 512;
    /// Panes in one window, parked ones included.
    pub const MAX_WINDOW_PANES: usize = 1024;
    /// Bytes of a session name.
    pub const MAX_NAME: usize = 64;

    /// Who the window is.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Hello {
        /// [`MAGIC`].
        pub magic: [u8; 8],
        /// [`VERSION`].
        pub version: u32,
        /// The window's process id.
        pub pid: u32,
        /// Its package version.
        pub app_version: String,
        /// Its engine's conformance revision.
        pub conformance_rev: u32,
        /// The saved-state version its snapshots use.
        pub saved_state_version: u32,
    }

    /// How a pane's program was started.
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LaunchMsg {
        /// Profile.
        pub profile: Option<String>,
        /// The integration script was injected.
        pub integrated: bool,
        /// Why integration could not be prepared.
        pub integration_error: Option<String>,
        /// Another start-up problem.
        pub warning: Option<String>,
        /// The program's file name.
        pub program: String,
        /// The job-report secret (wiped on drop of the [`PaneMsg`]).
        pub jobs_token: Option<String>,
    }

    /// One pane.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PaneMsg {
        /// Session.
        pub session: u64,
        /// Pane.
        pub pane: u64,
        /// PTY size: columns, rows, pixel width, pixel height.
        pub size: [u16; 4],
        /// How it was started.
        pub launch: LaunchMsg,
        /// The program's process id; 0 for a pane without one.
        pub pid: u32,
        /// The program runs and the frame carries its master and pidfd.
        pub live: bool,
        /// The program exited: `(code, signal)` as far as known.
        pub exited: Option<(Option<i32>, Option<i32>)>,
        /// Input not yet written to the program (wiped on drop).
        pub pending_input: Vec<u8>,
        /// The engine's saved state as a snapshot container with the whole
        /// history and inline images (wiped on drop).
        pub snapshot: Vec<u8>,
    }

    impl Drop for PaneMsg {
        fn drop(&mut self) {
            self.pending_input.zeroize();
            if let Some(t) = &mut self.launch.jobs_token {
                t.zeroize();
            }
            self.snapshot.zeroize();
        }
    }

    /// Why the daemon will not take the window.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum RefuseReason {
        /// A session has the name.
        NameTaken,
        /// A limit of the daemon would be passed.
        Limits,
        /// The daemon is held by another hand-over.
        Busy,
        /// The two sides speak different versions.
        Version,
        /// Anything else.
        Other,
    }

    /// The daemon's answer to a hello.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Welcome {
        /// [`VERSION`].
        pub version: u32,
        /// The daemon engine's conformance revision.
        pub conformance_rev: u32,
        /// The newest saved-state version the daemon reads.
        pub saved_state_version: u32,
    }

    /// What the window asks the daemon to hold.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Reserve {
        /// The session's name.
        pub name: String,
        /// The window's size in cells.
        pub cols: u16,
        /// See `cols`.
        pub rows: u16,
        /// Tabs.
        pub tabs: u32,
        /// Panes shown in tabs.
        pub panes: u32,
        /// Parked panes.
        pub parked: u32,
    }

    /// The ids the daemon holds for the window.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Reserved {
        /// The session's id.
        pub session: u64,
        /// One id per tab.
        pub tab_ids: Vec<u64>,
        /// One id per pane, parked ones included.
        pub pane_ids: Vec<u64>,
    }

    /// How a pane was started, for the daemon's records.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PaneStart {
        /// Pane.
        pub pane: u64,
        /// Profile.
        pub profile: Option<String>,
        /// Program and arguments (empty: the profile's own).
        pub argv: Vec<String>,
        /// Folder.
        pub cwd: Option<String>,
        /// Title.
        pub title: String,
    }

    /// The connection of a pane already sent.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PaneRemoteMsg {
        /// Session.
        pub session: u64,
        /// Pane.
        pub pane: u64,
        /// The facts (the daemon checks them again).
        pub remote: crabitty_session_proto::remote::RemoteSpawn,
        /// A command mark had come on the connection.
        pub marked: bool,
    }

    /// The window as a session.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SessionDoc {
        /// The layout with the reserved ids.
        pub doc: LayoutDoc,
        /// At most one entry per pane of the layout.
        pub facts: Vec<PaneStart>,
    }

    /// A frame of the endpoint.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Msg {
        /// Window: who it is.
        Hello(Hello),
        /// Daemon: go on.
        Welcome(Welcome),
        /// Daemon: no, and nothing is held.
        Refused {
            /// Why.
            reason: RefuseReason,
            /// The daemon's words.
            text: String,
        },
        /// Window: hold a name and ids.
        Reserve(Reserve),
        /// Daemon: held.
        Reserved(Reserved),
        /// Window: the layout.
        Session(Box<SessionDoc>),
        /// Window: one pane, with its descriptors when its program runs.
        Pane(PaneMsg),
        /// Window: every pane was sent.
        End,
        /// Daemon: the session runs.
        Bound {
            /// The session.
            session: u64,
            /// Panes the daemon does not run; the window keeps them.
            not_started: Vec<u64>,
        },
        /// Either side: stop; the daemon holds nothing afterwards.
        Failed(String),
        /// Window, on a new connection: does that session run?
        Query {
            /// The session of the `Reserved`.
            session: u64,
        },
        /// Daemon: no such session.
        Unknown,
        /// Window: hold the name, or the first free one after it, and ids
        /// (a daemon before this kind answers `Failed`).
        ReserveFree(Reserve),
        /// Daemon: held, under this name.
        ReservedAs {
            /// The name held.
            name: String,
            /// The ids held.
            reserved: Reserved,
        },
        /// Window: one pane whose program is named by its start time in
        /// microseconds, with the master when its program runs (macOS).
        PaneAt(PaneMsg, u64),
        /// Window: one pane kept by a pane host, with a claim on the host
        /// instead of descriptors (Windows).
        PaneHosted(PaneMsg, crabitty_pty::hostwire::HostClaim),
        /// Window: the connection the pane sent just before makes; only to
        /// a daemon that offers `REMOTE_MARKS`.
        PaneRemote(PaneRemoteMsg),
    }

    impl Msg {
        /// How many descriptors travel with this frame.
        #[must_use]
        pub fn fds(&self) -> usize {
            match self {
                Self::Pane(p) if p.live => 2,
                Self::PaneAt(p, _) if p.live => 1,
                _ => 0,
            }
        }

        /// The largest frame this kind may use.
        #[must_use]
        pub fn max_frame(&self) -> usize {
            match self {
                Self::Pane(_) | Self::PaneAt(..) | Self::PaneHosted(..) => MAX_FRAME,
                Self::Session(_) => MAX_SESSION_FRAME,
                _ => MAX_SMALL_FRAME,
            }
        }
    }

    /// Why a frame could not be written or read.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum WireError {
        /// The message does not fit a frame of its kind.
        TooLarge,
        /// The bytes are not one message of this endpoint.
        Invalid,
    }

    /// Encodes `m` as one frame, length first. The buffer is wiped when
    /// dropped: it may hold typed input.
    pub fn encode(m: &Msg) -> Result<Zeroizing<Vec<u8>>, WireError> {
        let body = Zeroizing::new(postcard::to_allocvec(m).map_err(|_| WireError::Invalid)?);
        if body.is_empty() || body.len() > m.max_frame() {
            return Err(WireError::TooLarge);
        }
        let len = u32::try_from(body.len()).map_err(|_| WireError::TooLarge)?;
        let mut f = Zeroizing::new(Vec::with_capacity(body.len() + 4));
        f.extend_from_slice(&len.to_le_bytes());
        f.extend_from_slice(&body);
        Ok(f)
    }

    /// Decodes one frame body: postcard without trailing bytes, within
    /// the size its kind may have, texts and id lists within their caps.
    pub fn decode(body: &[u8]) -> Result<Msg, WireError> {
        if body.is_empty() || body.len() > MAX_FRAME {
            return Err(WireError::Invalid);
        }
        let (m, rest): (Msg, &[u8]) =
            postcard::take_from_bytes(body).map_err(|_| WireError::Invalid)?;
        if !rest.is_empty() || body.len() > m.max_frame() {
            return Err(WireError::Invalid);
        }
        let ok = match &m {
            Msg::Refused { text, .. } | Msg::Failed(text) => text.len() <= MAX_TEXT,
            Msg::Reserved(r) => r.tab_ids.len() <= MAX_TABS && r.pane_ids.len() <= MAX_WINDOW_PANES,
            Msg::ReservedAs { name, reserved: r } => {
                !name.is_empty()
                    && name.len() <= MAX_NAME
                    && !name.chars().any(char::is_control)
                    && r.tab_ids.len() <= MAX_TABS
                    && r.pane_ids.len() <= MAX_WINDOW_PANES
            }
            Msg::Bound { not_started, .. } => not_started.len() <= MAX_WINDOW_PANES,
            _ => true,
        };
        if ok { Ok(m) } else { Err(WireError::Invalid) }
    }
}

use wire::Msg;

// ------------------------------------------------------------------ sentences

const NO_ANSWER: &str = "The session daemon did not answer in time.";
const LOST: &str = "The connection to the session daemon was lost.";
const NOT_UNDERSTOOD: &str = "The session daemon gave an answer this window does not understand.";
const TOO_OLD: &str = "The session daemon is an older version that cannot take a window.";
const NOT_READY: &str = "The session daemon is not ready to take a window.";
const OTHER_VERSION: &str =
    "The session daemon is a different version from this window and cannot take it.";
const NOT_OURS: &str = "The session daemon's connection point does not belong to you, so the \
                        window's programs were not moved.";
#[cfg(unix)]
const NO_WATCH: &str =
    "The window could not keep watch on the session daemon, so its programs were not moved.";
const TOO_MUCH_HISTORY: &str = "A pane holds more history than can be moved to a session.";
const TOO_MUCH_INPUT: &str = "A pane holds more unsent input than can be moved to a session.";

/// A sentence with the daemon's reason. A reason the daemon is known to
/// send on this path ends the sentence as a plain clause; any other text
/// is kept in brackets, without control characters.
fn with_detail(sentence: &str, detail: &str) -> String {
    let detail: String = detail.chars().filter(|c| !c.is_control()).collect();
    let detail = detail.trim().trim_end_matches('.');
    if detail.is_empty() {
        return format!("{sentence}.");
    }
    match plain_detail(detail) {
        Some(clause) => format!("{sentence}: {clause}."),
        None => format!("{sentence} ({detail})."),
    }
}

/// The daemon's refusal on the hand-over path as a clause a person can
/// follow: its limits on a new session, a session name it does not take,
/// and its stopping. `None` for any other text.
fn plain_detail(detail: &str) -> Option<String> {
    if detail == "the daemon is stopping" {
        return Some("it is stopping".to_owned());
    }
    // The daemon's name rule is already a plain clause.
    if detail.starts_with("a session name ") {
        return Some(detail.to_owned());
    }
    let count = |prefix: &str, suffix: &str| -> Option<u64> {
        detail
            .strip_prefix(prefix)?
            .strip_suffix(suffix)?
            .parse()
            .ok()
    };
    if let Some(n) = count("this daemon already has ", " sessions (its limit)") {
        return Some(format!("it may run at most {n} sessions"));
    }
    if let Some(n) = count("this daemon already has ", " panes (its limit)") {
        return Some(format!("it may hold at most {n} panes in all its sessions"));
    }
    if let Some(n) = count("this session already has ", " panes (its limit)") {
        return Some(format!("a session may have at most {n} panes"));
    }
    if let Some(n) = count("this session already has ", " tabs (its limit)") {
        return Some(format!("a session may have at most {n} tabs"));
    }
    None
}

fn channel(e: &io::Error) -> HandoverError {
    HandoverError::Channel(
        match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => NO_ANSWER,
            io::ErrorKind::InvalidData => NOT_UNDERSTOOD,
            _ => LOST,
        }
        .into(),
    )
}

/// The daemon said no.
fn said_no(m: Msg) -> HandoverError {
    match m {
        Msg::Failed(text) => HandoverError::Failed(with_detail(
            "The session daemon could not take the window",
            &text,
        )),
        Msg::Refused { reason, text } => {
            let (reason, text) = match reason {
                wire::RefuseReason::NameTaken => (
                    Refusal::NameTaken,
                    "A session of that name exists already.".to_owned(),
                ),
                wire::RefuseReason::Limits => (
                    Refusal::Limits,
                    with_detail(
                        "The session daemon cannot hold a window of this size",
                        &text,
                    ),
                ),
                wire::RefuseReason::Busy => (
                    Refusal::Busy,
                    "The session daemon is busy with another window or with an update. \
                     Try again in a moment."
                        .to_owned(),
                ),
                wire::RefuseReason::Version => {
                    return HandoverError::Unsupported(OTHER_VERSION.into());
                }
                wire::RefuseReason::Other => (
                    Refusal::Other,
                    with_detail("The session daemon refused the window", &text),
                ),
            };
            HandoverError::Refused { reason, text }
        }
        _ => HandoverError::Channel(NOT_UNDERSTOOD.into()),
    }
}

/// `s` cut to the endpoint's text cap on a character boundary.
fn clip(s: &str) -> String {
    let mut end = s.len().min(wire::MAX_TEXT);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

// ------------------------------------------------------------------ one line

/// One connection to the endpoint after its hello was welcomed: a Unix
/// socket on Linux and macOS, a named pipe on Windows.
#[cfg(unix)]
struct Line {
    sock: UnixStream,
}

#[cfg(unix)]
impl Line {
    /// Connects to the daemon's endpoint at `path` and says hello. The
    /// socket and the process behind it must be this user's. Also the
    /// daemon's process id, as the system names the socket's other end
    /// (`None` when it cannot tell).
    fn open(path: &Path, wait: Duration) -> Result<(Self, Option<u32>), HandoverError> {
        let me = rustix::process::geteuid().as_raw();
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(HandoverError::Unsupported(NOT_READY.into()));
            }
            Err(e) => return Err(channel(&e)),
        };
        if !meta.file_type().is_socket() || meta.uid() != me {
            return Err(HandoverError::Channel(NOT_OURS.into()));
        }
        let sock = UnixStream::connect(path).map_err(|e| channel(&e))?;
        let peer = crabitty_pty::handover::peer_cred(&sock).map_err(|e| channel(&e))?;
        if peer.uid != me {
            return Err(HandoverError::Channel(NOT_OURS.into()));
        }
        sock.set_write_timeout(Some(wait))
            .map_err(|e| channel(&e))?;
        let line = Self { sock };
        line.hello(wait)?;
        // Read again once the daemon has written: macOS names the last
        // process that used the other end, which is the daemon for sure
        // only after it answered (Linux names the same process either
        // way).
        let peer = crabitty_pty::handover::peer_cred(&line.sock).map_err(|e| channel(&e))?;
        if peer.uid != me {
            return Err(HandoverError::Channel(NOT_OURS.into()));
        }
        Ok((line, peer.pid))
    }

    /// Writes one whole frame, with its descriptors.
    fn write_frame(&self, frame: &[u8], fds: &[Fd<'_>]) -> io::Result<()> {
        if fds.is_empty() {
            (&self.sock).write_all(frame)
        } else {
            crabitty_pty::handover::send_fds(&self.sock, frame, fds)
        }
    }

    /// Reads one frame's body, all of it within `wait`. The daemon sends
    /// this side small frames only and never a descriptor.
    fn read_body(&self, wait: Duration) -> io::Result<Zeroizing<Vec<u8>>> {
        let until = Instant::now() + wait;
        let mut len = [0u8; 4];
        self.fill(&mut len, until)?;
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > wire::MAX_SMALL_FRAME {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut body = Zeroizing::new(vec![0u8; n]);
        self.fill(&mut body, until)?;
        Ok(body)
    }

    fn fill(&self, mut buf: &mut [u8], until: Instant) -> io::Result<()> {
        while !buf.is_empty() {
            let left = until.saturating_duration_since(Instant::now());
            // Waited for here and not with the socket's read time limit:
            // macOS refuses to set one once the daemon has closed, and
            // what it wrote before is still to be read. Waiting first is
            // also what keeps a reader from missing the end there
            // (`crabitty_pty::read_stream`).
            if left.is_zero() || !crabitty_pty::stream_readable(self.sock.as_fd(), Some(left))? {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match (&self.sock).read(buf) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => buf = &mut buf[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Windows: the pipe's writer, and the frames a reading thread of its own
/// took from the pipe (the pipe's reads have no deadline of their own).
/// Dropping it ends the connection; the thread ends with it.
#[cfg(windows)]
struct Line {
    writer: std::cell::RefCell<crabitty_ipc::endpoint::PipeWriter>,
    bodies: std::sync::mpsc::Receiver<io::Result<Zeroizing<Vec<u8>>>>,
    end: crabitty_ipc::endpoint::PipeShutdown,
    /// A watch on the end of the process that answered, when it could be
    /// opened (taken by the channel at its connect).
    daemon: Option<crabitty_ipc::endpoint::ProcessExit>,
}

#[cfg(windows)]
impl Drop for Line {
    fn drop(&mut self) {
        self.end.shutdown();
    }
}

#[cfg(windows)]
impl Line {
    /// Connects to the daemon's endpoint pipe `path` and says hello. The
    /// pipe's server must run as this user at this integrity level (the
    /// ipc crate checks it). Also the server's process id.
    fn open(path: &Path, wait: Duration) -> Result<(Self, u32), HandoverError> {
        use crabitty_ipc::IpcError;
        let conn = crabitty_ipc::endpoint::PipeConn::connect(path, Instant::now() + wait).map_err(
            |e| match e {
                IpcError::NoInstance => HandoverError::Unsupported(NOT_READY.into()),
                IpcError::Untrusted(_) => HandoverError::Channel(NOT_OURS.into()),
                IpcError::Unresponsive => HandoverError::Channel(NO_ANSWER.into()),
                IpcError::Io(e) => channel(&e),
                _ => HandoverError::Channel(LOST.into()),
            },
        )?;
        let pid = conn.server_pid().unwrap_or(0);
        // While the connection is up the server's id names the process
        // that answered; the watch is opened now, before that can change.
        let daemon = conn.watch_server().ok();
        let writer = conn.writer();
        let end = conn.shutdown_handle();
        let (tx, bodies) = std::sync::mpsc::channel();
        if let Err(e) = std::thread::Builder::new()
            .name("handover-read".into())
            .spawn(move || read_frames(conn, &tx))
        {
            end.shutdown();
            return Err(channel(&e));
        }
        let line = Self {
            writer: std::cell::RefCell::new(writer),
            bodies,
            end,
            daemon,
        };
        line.hello(wait)?;
        Ok((line, pid))
    }

    /// Writes one whole frame (nothing travels beside it).
    fn write_frame(&self, frame: &[u8], _fds: &[Fd<'_>]) -> io::Result<()> {
        self.writer.borrow_mut().write_all(frame)
    }

    /// The next frame's body the reading thread took, within `wait`.
    fn read_body(&self, wait: Duration) -> io::Result<Zeroizing<Vec<u8>>> {
        use std::sync::mpsc::RecvTimeoutError;
        match self.bodies.recv_timeout(wait) {
            Ok(body) => body,
            Err(RecvTimeoutError::Timeout) => Err(io::ErrorKind::TimedOut.into()),
            Err(RecvTimeoutError::Disconnected) => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

/// Windows: reads frames from the pipe until it ends or a frame is not one
/// this side reads (larger than the daemon ever sends this side); each
/// body, or the error that ended the reading, goes to `tx`.
#[cfg(windows)]
fn read_frames(
    mut conn: crabitty_ipc::endpoint::PipeConn,
    tx: &std::sync::mpsc::Sender<io::Result<Zeroizing<Vec<u8>>>>,
) {
    use std::io::Read as _;
    loop {
        let mut len = [0u8; 4];
        let got = conn.read_exact(&mut len).and_then(|()| {
            let n = u32::from_le_bytes(len) as usize;
            if n == 0 || n > wire::MAX_SMALL_FRAME {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            let mut body = Zeroizing::new(vec![0u8; n]);
            conn.read_exact(&mut body)?;
            Ok(body)
        });
        let failed = got.is_err();
        if tx.send(got).is_err() || failed {
            return;
        }
    }
}

impl Line {
    /// Says hello and waits for the welcome.
    fn hello(&self, wait: Duration) -> Result<(), HandoverError> {
        self.send(
            &Msg::Hello(wire::Hello {
                magic: wire::MAGIC,
                version: wire::VERSION,
                pid: std::process::id(),
                // The build stamp (at most 64 bytes).
                app_version: clip(crabitty_brand::VERSION_TEXT),
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
            }),
            &[],
        )?;
        match self.recv(wait)? {
            Msg::Welcome(w) if w.version == wire::VERSION => Ok(()),
            Msg::Welcome(_) => Err(HandoverError::Unsupported(OTHER_VERSION.into())),
            m => Err(said_no(m)),
        }
    }

    /// Writes one frame. When that fails because the daemon has closed
    /// already, its last words (a refusal or a failure) are the error.
    fn send(&self, m: &Msg, fds: &[Fd<'_>]) -> Result<(), HandoverError> {
        if fds.len() != m.fds() {
            return Err(HandoverError::Channel(NOT_UNDERSTOOD.into()));
        }
        let frame = wire::encode(m).map_err(|e| match (e, m) {
            (wire::WireError::TooLarge, Msg::Pane(_) | Msg::PaneAt(..) | Msg::PaneHosted(..)) => {
                HandoverError::Failed(TOO_MUCH_HISTORY.into())
            }
            _ => HandoverError::Channel(NOT_UNDERSTOOD.into()),
        })?;
        match self.write_frame(&frame, fds) {
            Ok(()) => Ok(()),
            Err(e) => match self.recv(LAST_WORDS_WAIT) {
                Ok(m @ (Msg::Failed(_) | Msg::Refused { .. })) => Err(said_no(m)),
                _ => Err(channel(&e)),
            },
        }
    }

    /// Reads one frame, all of it within `wait`.
    fn recv(&self, wait: Duration) -> Result<Msg, HandoverError> {
        let body = self.read_body(wait).map_err(|e| channel(&e))?;
        wire::decode(&body).map_err(|_| HandoverError::Channel(NOT_UNDERSTOOD.into()))
    }

    /// The next frame, a refusal or a failure turned into the error.
    fn answer(&self, wait: Duration) -> Result<Msg, HandoverError> {
        match self.recv(wait)? {
            m @ (Msg::Failed(_) | Msg::Refused { .. }) => Err(said_no(m)),
            m => Ok(m),
        }
    }
}

// ------------------------------------------------------------------ the channel

/// One hand-over as the core drives it.
struct Channel {
    /// The daemon's endpoint.
    path: PathBuf,
    /// The connection the hand-over runs on. `None` after the daemon
    /// refused (it closes then) and after the window gave up.
    line: Option<Line>,
    /// The daemon's process as it was at the last connect.
    #[cfg(unix)]
    daemon: Option<crabitty_pty::handover::ProcWatch>,
    /// Windows: the daemon's process as it was at the last connect, when a
    /// handle to wait on could be had.
    #[cfg(windows)]
    daemon: Option<crabitty_ipc::endpoint::ProcessExit>,
    /// Windows, without a watch: when the first question went unanswered
    /// ([`UNWATCHED_BOUND`] counts from there).
    #[cfg(windows)]
    unwatched_since: Option<Instant>,
    /// The daemon offers `REMOTE_MARKS` (its control hello said so): a
    /// pane's connection goes with the pane (`PaneRemote`). An older
    /// daemon could not read that frame.
    remote_marks: bool,
    /// The daemon could not read `ReserveFree` (it is older): names are
    /// asked for as they are.
    names_as_asked: bool,
}

impl Channel {
    fn connect(path: PathBuf, remote_marks: bool) -> Result<Self, HandoverError> {
        let mut ch = Self {
            path,
            line: None,
            daemon: None,
            #[cfg(windows)]
            unwatched_since: None,
            remote_marks,
            names_as_asked: false,
        };
        ch.reconnect()?;
        Ok(ch)
    }

    /// A new connection, and a watch on the process that answered it.
    /// Unix: no transfer starts without one. Windows: the watch is kept
    /// when it could be opened; without it [`UNWATCHED_BOUND`] decides.
    fn reconnect(&mut self) -> Result<(), HandoverError> {
        self.line = None;
        #[cfg_attr(unix, allow(unused_mut))]
        let (mut line, pid) = Line::open(&self.path, STEP_WAIT)?;
        #[cfg(unix)]
        {
            // No transfer starts without a watch, and no watch without the
            // daemon's process id.
            let pid = pid.ok_or_else(|| HandoverError::Channel(NO_WATCH.into()))?;
            // macOS names a process by its id and its start time: the
            // start time is read from the process that answered (elsewhere
            // the watch itself names it, and the facts are not read).
            let started = crabitty_pty::process::facts(pid)
                .ok()
                .flatten()
                .map(|f| f.started_us);
            let watch = crabitty_pty::handover::watch_process(pid, started)
                .map_err(|_| HandoverError::Channel(NO_WATCH.into()))?;
            self.daemon = Some(watch);
        }
        #[cfg(windows)]
        {
            let _ = pid;
            self.daemon = line.daemon.take();
            self.unwatched_since = None;
        }
        self.line = Some(line);
        Ok(())
    }

    fn line(&self) -> Result<&Line, HandoverError> {
        self.line
            .as_ref()
            .ok_or_else(|| HandoverError::Channel(LOST.into()))
    }
}

impl HandoverChannel for Channel {
    fn reserve(&mut self, r: &Reserve) -> Result<Reserved, HandoverError> {
        // After a refusal the daemon has closed: another name is tried on
        // a new connection.
        if self.line.is_none() {
            self.reconnect()?;
        }
        let line = self.line()?;
        let free = r.free_name && !self.names_as_asked;
        let ask = wire::Reserve {
            name: r.name.clone(),
            cols: r.cols,
            rows: r.rows,
            tabs: r.tabs,
            panes: r.panes,
            parked: r.parked,
        };
        let ask = if free {
            Msg::ReserveFree(ask)
        } else {
            Msg::Reserve(ask)
        };
        let asked = line.send(&ask, &[]).and_then(|()| line.answer(STEP_WAIT));
        let counts = |got: &wire::Reserved| {
            got.tab_ids.len() == r.tabs as usize
                && got.pane_ids.len() == (r.panes as usize).saturating_add(r.parked as usize)
        };
        match asked {
            Ok(Msg::Reserved(got)) if counts(&got) => Ok(Reserved {
                session: got.session,
                tab_ids: got.tab_ids,
                pane_ids: got.pane_ids,
                name: None,
            }),
            Ok(Msg::ReservedAs {
                name,
                reserved: got,
            }) if free && counts(&got) => Ok(Reserved {
                session: got.session,
                tab_ids: got.tab_ids,
                pane_ids: got.pane_ids,
                name: Some(name),
            }),
            Ok(_) => {
                self.line = None;
                Err(HandoverError::Channel(NOT_UNDERSTOOD.into()))
            }
            // A daemon from before `ReserveFree` cannot read it and says
            // so with `Failed` (it holds nothing then): asked again, on a
            // new connection, for the name as it is.
            Err(HandoverError::Failed(_)) if free => {
                self.line = None;
                self.names_as_asked = true;
                self.reserve(&Reserve {
                    free_name: false,
                    ..r.clone()
                })
            }
            Err(e) => {
                self.line = None;
                Err(e)
            }
        }
    }

    fn send_session(&mut self, doc: LayoutDoc, facts: Vec<PaneStart>) -> Result<(), HandoverError> {
        let facts = facts
            .into_iter()
            .map(|f| wire::PaneStart {
                pane: f.pane,
                profile: f.profile.as_deref().map(clip),
                argv: f.argv.iter().map(|a| clip(a)).collect(),
                // A folder cut short would be another folder.
                cwd: f.cwd.filter(|c| c.len() <= wire::MAX_TEXT),
                title: clip(&f.title),
            })
            .collect();
        self.line()?.send(
            &Msg::Session(Box::new(wire::SessionDoc { doc, facts })),
            &[],
        )
    }

    fn send_pane(&mut self, p: &PaneOffer<'_>) -> Result<(), HandoverError> {
        if p.quiet.pending.len() > wire::MAX_PENDING_INPUT {
            return Err(HandoverError::Failed(TOO_MUCH_INPUT.into()));
        }
        let snapshot = crabitty_session_proto::snapshot::encode(
            p.state,
            p.params,
            &crabitty_session_proto::snapshot::EncodeOptions {
                history_rows: None,
                inline_images: true,
                seq: p.seq,
                input_ack: 0,
            },
        )
        .map_err(|_| HandoverError::Failed(TOO_MUCH_HISTORY.into()))?
        .bytes;
        let fds = p.quiet.fds.as_ref();
        let msg = wire::PaneMsg {
            session: p.session,
            pane: p.pane,
            size: [
                p.size.cols.max(1),
                p.size.rows.max(1),
                p.size.pixel_width,
                p.size.pixel_height,
            ],
            launch: wire::LaunchMsg {
                profile: p.launch.profile.as_deref().map(clip),
                integrated: p.launch.integrated,
                integration_error: p.launch.integration_error.as_deref().map(clip),
                warning: p.launch.warning.as_deref().map(clip),
                program: clip(&p.launch.program),
                jobs_token: p.launch.jobs_token.as_ref().map(|t| t.as_str().to_owned()),
            },
            pid: fds.map_or(0, |f| f.pid),
            live: fds.is_some(),
            exited: fds
                .is_none()
                .then(|| p.quiet.exit.map_or((None, None), |s| (s.code, s.signal))),
            pending_input: p.quiet.pending.clone(),
            snapshot,
        };
        // The connection it makes, when it is one and the daemon can read
        // it: its fact and its marks mode go right after the pane.
        let remote = p
            .launch
            .remote
            .as_ref()
            .filter(|_| self.remote_marks)
            .map(|r| {
                Msg::PaneRemote(wire::PaneRemoteMsg {
                    session: p.session,
                    pane: p.pane,
                    remote: crabitty_core::launch::remote_to_wire(r),
                    marked: p.marked,
                })
            });
        let line = self.line()?;
        // Linux: the master and the pidfd travel; macOS: the master, and
        // the program's start time in the frame.
        #[cfg(unix)]
        let sent = match fds {
            Some(f) => {
                let frame = match f.started_us() {
                    Some(t) => Msg::PaneAt(msg, t),
                    None => Msg::Pane(msg),
                };
                line.send(&frame, &f.fds())
            }
            None => line.send(&Msg::Pane(msg), &[]),
        };
        // Windows: the claim on the pane's host, armed for the daemon when
        // the pane came to rest; nothing travels beside the frame.
        #[cfg(windows)]
        let sent = match fds {
            Some(f) => line.send(&Msg::PaneHosted(msg, f.claim.clone()), &[]),
            None => line.send(&Msg::Pane(msg), &[]),
        };
        sent?;
        if let Some(m) = remote {
            line.send(&m, &[])?;
        }
        Ok(())
    }

    fn end(&mut self) -> Result<Bound, HandoverError> {
        let line = self.line()?;
        line.send(&Msg::End, &[])?;
        match line.answer(STEP_WAIT)? {
            Msg::Bound {
                session,
                not_started,
            } => Ok(Bound {
                session,
                not_started,
            }),
            _ => Err(HandoverError::Channel(NOT_UNDERSTOOD.into())),
        }
    }

    fn abandon(&mut self, why: &str) {
        if let Some(line) = self.line.take()
            && let Ok(frame) = wire::encode(&Msg::Failed(clip(why)))
        {
            let _ = line.write_frame(&frame, &[]);
        }
    }

    fn query(&mut self, session: u64) -> Result<Query, HandoverError> {
        // The old connection is of no use once its end went unanswered.
        self.line = None;
        // Only the two plain answers decide. Anything else, a failure
        // included, leaves the question open: the window must not read
        // while the daemon may. That holds for the hello as well: the
        // daemon says "failed" for a connection it could not serve, and
        // that says nothing about the session.
        let open = |e: HandoverError| HandoverError::Channel(e.text().to_owned());
        let (line, _) = Line::open(&self.path, QUERY_WAIT).map_err(open)?;
        line.send(&Msg::Query { session }, &[]).map_err(open)?;
        match line.recv(QUERY_WAIT)? {
            Msg::Bound {
                session: s,
                not_started,
            } if s == session => Ok(Query::Bound(Bound {
                session,
                not_started,
            })),
            Msg::Unknown => Ok(Query::Unknown),
            _ => Err(HandoverError::Channel(NOT_UNDERSTOOD.into())),
        }
    }

    /// Windows: the wait on the daemon's process handle. Where none could
    /// be had (or a wait on it failed), the daemon is taken as gone once
    /// [`UNWATCHED_BOUND`] has passed since the first unanswered question,
    /// so the window's panes do not stay paused for good.
    #[cfg(windows)]
    fn daemon_exited(&mut self, wait: Duration) -> bool {
        if let Some(watch) = &self.daemon {
            match watch.wait(wait) {
                Ok(gone) => return gone,
                Err(_) => self.daemon = None,
            }
        }
        let since = *self.unwatched_since.get_or_insert_with(Instant::now);
        std::thread::sleep(wait);
        since.elapsed() >= UNWATCHED_BOUND
    }

    /// Unix: the watch on the daemon's process.
    #[cfg(unix)]
    fn daemon_exited(&mut self, wait: Duration) -> bool {
        let Some(fd) = &self.daemon else {
            std::thread::sleep(wait);
            return false;
        };
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let Ok(t) = rustix::event::Timespec::try_from(left) else {
                return false;
            };
            let mut p = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
            match rustix::event::poll(&mut p, Some(&t)) {
                Ok(n) => return n > 0,
                Err(rustix::io::Errno::INTR) if !left.is_zero() => {}
                Err(_) => {
                    std::thread::sleep(until.saturating_duration_since(Instant::now()));
                    return false;
                }
            }
        }
    }
}

// ------------------------------------------------------------------ the connector

impl HandoverConnector for Connector {
    fn connect(&self) -> Result<Box<dyn HandoverChannel>, HandoverError> {
        // The usual connection first: it starts the daemon when none
        // runs, and its hello says whether this daemon takes windows.
        let conn = self.admin_connection(None).map_err(|e| {
            HandoverError::Channel(with_detail("The session daemon could not be reached", &e))
        })?;
        let features = conn.server().features;
        let takes = features & crabitty_session_proto::features::PROMOTE != 0;
        let remote_marks = features & crabitty_session_proto::features::REMOTE_MARKS != 0;
        drop(conn);
        if !takes {
            return Err(HandoverError::Unsupported(TOO_OLD.into()));
        }
        let endpoint = self.local_endpoint().map_err(|e| {
            HandoverError::Channel(with_detail("The session daemon could not be reached", &e))
        })?;
        #[cfg(unix)]
        let path = endpoint.path.with_extension("adopt");
        // Windows: the daemon serves `<endpoint>.adopt`, the pipe's whole
        // name with `.adopt` after it; a name with a dot in it keeps all
        // of it.
        #[cfg(windows)]
        let path = {
            let mut name = endpoint.path.into_os_string();
            name.push(".adopt");
            PathBuf::from(name)
        };
        Ok(Box::new(Channel::connect(path, remote_marks)?))
    }

    fn attach(&self, name: &str, waker: Arc<dyn Waker>) -> Result<Box<dyn SessionLink>, String> {
        SessionConnector::attach(
            self,
            AttachTarget::Local {
                session: Some(name.to_owned()),
                new: false,
                launch: None,
            },
            Role::ReadWrite,
            ViewMode::Follow,
            waker,
        )
    }
}

/// Installs a [`Connector`] as the core's hand-over connector; like
/// [`crate::install`] this connects to nothing.
pub fn install(launch: &crabitty_core::LaunchOptions) {
    crabitty_core::instance::set_handover_connector(Some(Arc::new(Connector::lazy(launch))));
}

// A stand-in endpoint on a Unix socket: Linux and macOS.
#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    /// A stand-in for the daemon's endpoint that serves one connection:
    /// for each frame the window sends, the next of `answers`.
    fn serve(tag: &str, answers: Vec<Msg>) -> (PathBuf, std::thread::JoinHandle<()>) {
        let dir =
            std::env::temp_dir().join(format!("gui-handover-unit-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("s.adopt");
        let listener = UnixListener::bind(&path).expect("bind");
        let served = std::thread::spawn(move || {
            let (sock, _) = listener.accept().expect("accept");
            let line = Line { sock };
            for a in answers {
                if line.recv(Duration::from_secs(5)).is_err() {
                    return;
                }
                let frame = wire::encode(&a).expect("frame");
                if line.write_frame(&frame, &[]).is_err() {
                    return;
                }
            }
            // Keeps the socket until the window has read the last answer.
            let _ = line.recv(Duration::from_secs(5));
        });
        (path, served)
    }

    fn ask(tag: &str, answers: Vec<Msg>) -> Result<Query, HandoverError> {
        let (path, served) = serve(tag, answers);
        let mut ch = Channel {
            path: path.clone(),
            line: None,
            daemon: None,
            remote_marks: false,
            names_as_asked: false,
        };
        let got = ch.query(7);
        drop(ch);
        served.join().expect("the stand-in");
        let _ = std::fs::remove_dir_all(path.parent().expect("folder"));
        got
    }

    fn welcome() -> Msg {
        Msg::Welcome(wire::Welcome {
            version: wire::VERSION,
            conformance_rev: 0,
            saved_state_version: 0,
        })
    }

    /// After an unanswered end the window reads its terminals again only
    /// on a plain "no such session". A failure or a refusal on the
    /// question's own connection says nothing about the session.
    #[test]
    fn only_a_plain_answer_to_the_question_decides() {
        let open: Vec<(&str, Vec<Msg>)> = vec![
            (
                "hello-failed",
                vec![Msg::Failed("the hello could not be read".into())],
            ),
            (
                "hello-busy",
                vec![Msg::Refused {
                    reason: wire::RefuseReason::Busy,
                    text: String::new(),
                }],
            ),
            (
                "hello-version",
                vec![Msg::Refused {
                    reason: wire::RefuseReason::Version,
                    text: String::new(),
                }],
            ),
            (
                "question-failed",
                vec![welcome(), Msg::Failed("the daemon is stopping".into())],
            ),
            (
                "other-session",
                vec![
                    welcome(),
                    Msg::Bound {
                        session: 8,
                        not_started: Vec::new(),
                    },
                ],
            ),
            ("no-answer", vec![welcome()]),
        ];
        for (tag, answers) in open {
            let got = ask(tag, answers);
            assert!(
                matches!(got, Err(HandoverError::Channel(_))),
                "{tag}: {got:?}"
            );
        }
        assert_eq!(
            ask("unknown", vec![welcome(), Msg::Unknown]),
            Ok(Query::Unknown)
        );
        assert_eq!(
            ask(
                "bound",
                vec![
                    welcome(),
                    Msg::Bound {
                        session: 7,
                        not_started: vec![3],
                    },
                ],
            ),
            Ok(Query::Bound(Bound {
                session: 7,
                not_started: vec![3],
            }))
        );
    }

    /// The text a person reads for a refusal.
    fn refused_text(reason: wire::RefuseReason, text: &str) -> String {
        said_no(Msg::Refused {
            reason,
            text: text.into(),
        })
        .text()
        .to_owned()
    }

    /// The daemon's known refusals read as one sentence; an unknown text
    /// stays in brackets, without control characters.
    #[test]
    fn the_daemons_known_refusals_become_plain_clauses() {
        use wire::RefuseReason::{Limits, Other};
        let size = "The session daemon cannot hold a window of this size";
        assert_eq!(
            refused_text(Limits, "this daemon already has 64 sessions (its limit)"),
            format!("{size}: it may run at most 64 sessions.")
        );
        assert_eq!(
            refused_text(Limits, "this daemon already has 512 panes (its limit)"),
            format!("{size}: it may hold at most 512 panes in all its sessions.")
        );
        assert_eq!(
            refused_text(Limits, "this session already has 32 panes (its limit)"),
            format!("{size}: a session may have at most 32 panes.")
        );
        assert_eq!(
            refused_text(Limits, "this session already has 16 tabs (its limit)"),
            format!("{size}: a session may have at most 16 tabs.")
        );
        let refused = "The session daemon refused the window";
        assert_eq!(
            refused_text(Other, "the daemon is stopping"),
            format!("{refused}: it is stopping.")
        );
        assert_eq!(
            refused_text(Other, "a session name has 1 to 64 characters"),
            format!("{refused}: a session name has 1 to 64 characters.")
        );
        assert_eq!(
            refused_text(Other, "a window has a pane in every tab"),
            format!("{refused} (a window has a pane in every tab).")
        );
        assert_eq!(
            refused_text(Other, "odd\u{1b}[2J text\n."),
            format!("{refused} (odd[2J text).")
        );
        assert_eq!(refused_text(Other, " "), format!("{refused}."));
        match said_no(Msg::Failed("the daemon is stopping".into())) {
            HandoverError::Failed(t) => assert_eq!(
                t,
                "The session daemon could not take the window: it is stopping."
            ),
            e => panic!("{e:?}"),
        }
    }

    /// No sentence of this file holds a run of spaces, a line break or a
    /// tab (a string literal broken across lines without its continuation
    /// mark would).
    #[test]
    fn no_sentence_holds_a_run_of_spaces_or_a_line_break() {
        use wire::RefuseReason::{Busy, Limits, NameTaken, Other, Version};
        let mut texts: Vec<String> = [
            NO_ANSWER,
            LOST,
            NOT_UNDERSTOOD,
            TOO_OLD,
            NOT_READY,
            OTHER_VERSION,
            NOT_OURS,
            NO_WATCH,
            TOO_MUCH_HISTORY,
            TOO_MUCH_INPUT,
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        for reason in [Busy, Limits, NameTaken, Other, Version] {
            texts.push(refused_text(
                reason,
                "this session already has 16 tabs (its limit)",
            ));
            texts.push(refused_text(reason, ""));
        }
        for t in &texts {
            assert!(!t.contains("  "), "{t:?}");
            assert!(!t.contains(['\n', '\r', '\t']), "{t:?}");
            assert!(t.ends_with('.'), "{t:?}");
        }
    }
}
