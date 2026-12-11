//! Single-instance IPC (`docs/specs/daily-driver.md` section 10; ADR 0126).
//!
//! A second launch connects to the running instance's per-user endpoint,
//! says hello, asks for a window or tab, and exits. Nothing listens on a
//! network: Linux and macOS use a Unix stream socket in a private directory
//! (macOS: written and type-checked, not yet run on a Mac), Windows a local
//! named pipe whose ACL admits only the user.
//!
//! **Wire format, version 1** (frozen; changes add a new version and keep
//! answering version 1):
//! - Each message is a frame: a 4-byte little-endian length `n`
//!   (1 ≤ n ≤ [`MAX_FRAME_BYTES`]) followed by exactly `n` bytes of
//!   postcard (trailing bytes inside a frame are an error).
//! - The client's first frame is [`ClientHello`]: [`MAGIC`], the protocol
//!   versions it speaks, its application version. The server answers
//!   [`ServerHello`] with the chosen version, or
//!   [`ServerHello::Incompatible`]; then the client starts its own process
//!   (two builds side by side never talk across versions).
//! - Then exactly one [`Request`] and one [`Response`]; the connection
//!   closes.
//! - Every string and list has a cap ([`MAX_ARGS`], [`MAX_ARG_BYTES`],
//!   [`MAX_PROFILE_BYTES`], [`MAX_TOKEN_BYTES`], [`MAX_VERSIONS`],
//!   [`MAX_APP_VERSION_BYTES`]); a frame that breaks a cap or does not
//!   decode closes the connection.
//!
//! **Version 2** (remote-sessions spec 8.3) is version 1 plus one request
//! kind, [`Request::OpenSession`] (a session window: `attach --window`,
//! `new --window`), appended to the enum so the encodings of `Open` and
//! `Activate` are unchanged. The client offers `[1, 2]`; the server picks
//! the highest version both speak. A version-1 client is still answered:
//! under version 1 the server decodes the frozen version-1 request enum,
//! in which an `OpenSession` does not exist (it does not decode, so the
//! connection closes). A client that needs `OpenSession` and gets version
//! 1 treats the server as [`IpcError::Incompatible`]. (Hello also requires
//! equal application versions, so in practice both sides of a successful
//! hello speak version 2; version 1 stays for the frozen-format rule.)
//!
//! **Version 3** (window hand-over) is version 2 plus two request kinds,
//! appended in the same way: [`Request::Windows`] asks for the instance's
//! plain windows (the ones that are not session windows) and
//! [`Request::Promote`] asks it to hand one of them over to the session
//! daemon. Two answers come with them, [`Response::Windows`] and
//! [`Response::Promoted`]; they are only ever sent to a version-3 request.
//! The client offers `[1, 2, 3]`. A version-2 client is still answered:
//! under version 2 the server decodes the frozen version-2 request enum,
//! in which the two new kinds do not exist. A client that needs one of
//! them and gets an older version treats the server as
//! [`IpcError::Incompatible`]. A `Promote` is answered when the hand-over's
//! outcome is known, which takes longer than a window opening: the server
//! waits up to [`PROMOTE_REPLY_TIMEOUT`] for it and the client
//! [`PROMOTE_RESPONSE_TIMEOUT`].
//!
//! Version 3 has a third request kind, appended after those two:
//! [`Request::Inside`] asks whether the requesting process runs in one of
//! the instance's plain windows. The request carries nothing; the server
//! answers [`Response::Inside`] from the process id the operating system
//! reports for the connection. The in-terminal client asks it before it
//! offers to open its session as a window: a yes means that this instance
//! shows the terminal the client runs in, so a window it opens appears in
//! front of the user.
//!
//! **Version 4** (layout files) is version 3 plus two request kinds,
//! appended in the same way: [`Request::LayoutApply`] asks the instance to
//! open the windows a layout file describes and [`Request::LayoutSave`]
//! asks for its open windows as the text of a layout file. Two answers come
//! with them, [`Response::LayoutApplied`] and [`Response::LayoutSaved`];
//! they are only ever sent to a version-4 request. The client offers
//! `[1, 2, 3, 4]`. A version-3 client is still answered: under version 3
//! the server decodes the frozen version-3 request enum, in which the two
//! new kinds do not exist. A client that needs one of them and gets an
//! older version treats the server as [`IpcError::Incompatible`] and sends
//! nothing. A `LayoutApply` carries the file's path and the SHA-256 of the
//! bytes the client read, never the file's text: the instance reads the
//! file itself, refuses when the hash differs, and decides by itself
//! whether the file needs trust and has it. Windows open one at a time, so
//! the answer takes as long as they do: the server waits up to
//! [`LAYOUT_REPLY_TIMEOUT`] for it and the client
//! [`LAYOUT_RESPONSE_TIMEOUT`].
//!
//! **Version 5** (a note for a new session window) is version 4 plus one
//! request kind, appended in the same way: [`Request::OpenSessionNoted`]
//! holds the frozen [`OpenSessionRequest`] unchanged and, beside it, the
//! one sentence the new window shows once when it opens (at most
//! [`MAX_NOTE_BYTES`] bytes). The server queues it exactly as an
//! `OpenSession`, the note in [`OpenSessionWindow::note`]; it checks the
//! note's length and nothing else, and the instance cleans the text before
//! a window shows it. No answer is added. The client offers
//! `[1, 2, 3, 4, 5]`. A version-4 client is still answered: under version 4
//! the server decodes the frozen version-4 request enum, in which the new
//! kind does not exist. A client that gets version 2, 3 or 4 does not give
//! up: it sends the plain `OpenSession` without the note
//! ([`Request::for_version`]), so the window opens and only the note is
//! lost, as it was before version 5.
//!
//! **Roles.**
//! - Client: [`connect`] (the launcher; on Windows also the single
//!   executable before any window exists).
//! - Server: [`Listener::bind`] before the toolkit starts, then
//!   [`Listener::serve`] after the first frame. The accept thread does the
//!   handshake, validates the request into an [`InstanceRequest`], queues
//!   it as an [`Incoming`], calls the shell's wake function (the shell
//!   wraps its `crabitty_core::Waker`), and waits up to
//!   [`REPLY_TIMEOUT`] for the UI thread's [`Incoming::reply`].
//!
//! Requests never carry the client's environment; nothing in them is run
//! through a shell (the command stays an argument vector); the only file
//! system access a request causes on the server is the check that its
//! working directory is an existing directory.

#![deny(unsafe_code)]

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub mod endpoint;
mod layout;
mod request;
mod server;
mod sys;

pub use layout::{
    LayoutOutcome, LayoutReport, LayoutSaved, LayoutWindowReport, MAX_LAYOUT_LINE_BYTES,
    MAX_LAYOUT_LINES, MAX_LAYOUT_NOTE_BYTES, MAX_LAYOUT_PART_BYTES, MAX_LAYOUT_PARTS,
    MAX_LAYOUT_PATH_BYTES, MAX_LAYOUT_TEXT_BYTES, MAX_LAYOUT_WINDOWS, SavedLayout,
};
pub use request::{
    ApplyLayout, InstanceRequest, LayoutRequest, OpenSessionWindow, OpenWindow, PromoteWindow,
    SaveLayout, WindowsRequest, window_name_is_valid,
};
pub use server::{
    Incoming, IncomingLayout, IncomingSession, IncomingWindows, Replier, ServeOptions, Server,
};

/// First field of every hello: `CRBTIPC` and a NUL.
pub const MAGIC: [u8; 8] = *b"CRBTIPC\0";

/// The newest protocol version this build speaks.
pub const PROTOCOL_VERSION: u16 = 5;

/// The oldest protocol version this build still answers (frozen format).
pub const MIN_PROTOCOL_VERSION: u16 = 1;

/// Largest SSH host alias in [`OpenSessionRequest`], in bytes (the alias
/// rule of remote-sessions spec 7.2).
pub const MAX_HOST_BYTES: usize = 255;

/// Largest session name in [`OpenSessionRequest`], in bytes (64 bytes of
/// a name, or `tmux:` and a name; a tmux session name is at most 64).
pub const MAX_SESSION_NAME_BYTES: usize = 69;

/// Largest note in a [`Request::OpenSessionNoted`], in bytes of UTF-8.
/// The same number as the longest note a session window keeps
/// (`crabitty_core::launch::NOTE_MAX`; this crate does not depend on the
/// core, so a test in the core checks that the two are equal).
pub const MAX_NOTE_BYTES: usize = 512;

/// Largest window name in [`Request::Promote`] and [`WindowInfo`], in
/// bytes (the session name rule: `[A-Za-z0-9._-]`, 1 to 64).
pub const MAX_WINDOW_NAME_BYTES: usize = 64;

/// Most windows in a [`Response::Windows`]; a longer list is cut.
pub const MAX_WINDOWS: usize = 256;

/// Largest window title in a [`WindowInfo`], in bytes; a longer title is
/// cut (with [`MAX_WINDOWS`] of them a list still fits one frame).
pub const MAX_TITLE_BYTES: usize = 512;

/// Largest frame body, in bytes.
pub const MAX_FRAME_BYTES: u32 = 256 * 1024;

/// Most command-line arguments in a request.
pub const MAX_ARGS: usize = 4096;

/// Largest single argument or path, in bytes.
pub const MAX_ARG_BYTES: usize = 32 * 1024;

/// Largest profile name, in bytes.
pub const MAX_PROFILE_BYTES: usize = 256;

/// Largest activation token, in bytes.
pub const MAX_TOKEN_BYTES: usize = 4096;

/// Most protocol versions in a [`ClientHello`].
pub const MAX_VERSIONS: usize = 16;

/// Largest application version string in a hello, in bytes.
pub const MAX_APP_VERSION_BYTES: usize = 64;

/// How long the client waits for the server's hello before it treats the
/// instance as unresponsive and starts its own process. The server allows
/// a client the same time for each of its frames.
pub const HELLO_TIMEOUT: Duration = Duration::from_millis(500);

/// The server answers every request within this time (spec 10.4) or sends
/// [`Response::Failed`]; opening the window continues asynchronously. A
/// second: an app that is busy for a moment (its first window still
/// starting, a slow machine) still confirms, and a second launch is not
/// told of a failure that is none; an app that is stuck is noticed a second
/// later than it could be.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the client waits for the [`Response`] after sending its
/// request (the server's [`REPLY_TIMEOUT`] plus scheduling slack).
pub const RESPONSE_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long the server waits for the UI thread's answer to a
/// [`Request::Promote`]: the answer comes when the hand-over's outcome is
/// known. The shell itself answers earlier, with a plain reason, when the
/// outcome stays open; this is the limit behind that.
pub const PROMOTE_REPLY_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the client waits for the [`Response`] to a
/// [`Request::Promote`] ([`PROMOTE_REPLY_TIMEOUT`] plus slack).
pub const PROMOTE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(25);

/// How long the server waits for the UI thread's answer to a
/// [`Request::LayoutApply`]: the answer comes when the last window of the
/// layout has opened, and they open one at a time.
pub const LAYOUT_REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the client waits for the [`Response`] to a
/// [`Request::LayoutApply`] ([`LAYOUT_REPLY_TIMEOUT`] plus slack).
pub const LAYOUT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(65);

/// How long the server waits for the UI thread's answer to a
/// [`Request::LayoutSave`] (the UI thread reads each pane's folder and
/// foreground program for it).
pub const LAYOUT_SAVE_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the client waits for the [`Response`] to a
/// [`Request::LayoutSave`] ([`LAYOUT_SAVE_REPLY_TIMEOUT`] plus slack).
pub const LAYOUT_SAVE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);

/// The client's first frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    /// [`MAGIC`].
    pub magic: [u8; 8],
    /// Versions the client speaks, lowest first.
    pub versions: Vec<u16>,
    /// The client's application version (`CARGO_PKG_VERSION`).
    pub app_version: String,
}

/// The server's answer to [`ClientHello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerHello {
    /// Go ahead with this version.
    Accept {
        /// Chosen protocol version.
        version: u16,
        /// The server's application version.
        app_version: String,
        /// The server's process id (Windows: for `AllowSetForegroundWindow`).
        pid: u32,
    },
    /// No common version, or different application builds.
    Incompatible,
}

/// Bytes of an OS string: UTF-8 on Unix (lossless `OsStr` bytes), UTF-16
/// code units encoded as little-endian bytes on Windows (lossless
/// `encode_wide`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsBytes(pub Vec<u8>);

/// What the second launch wants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Open a window (or a tab, per `as_tab` or `instance.open`).
    Open(OpenRequest),
    /// Only bring the most recent window to the front.
    Activate {
        /// Activation token (see [`OpenRequest::activation_token`]).
        activation_token: Option<String>,
    },
    /// Version 2: open a session window (remote-sessions spec 8.3).
    OpenSession(OpenSessionRequest),
    /// Version 3: which plain windows does the instance show? Answered
    /// [`Response::Windows`].
    Windows,
    /// Version 3: hand a plain window over to the session daemon. Answered
    /// [`Response::Promoted`] with the session's name once the outcome is
    /// known, else [`Response::Failed`] with the reason.
    Promote {
        /// The window's name, exactly; `None`: the window the requesting
        /// process runs in (the server finds it from the peer's process
        /// id, never from the message).
        window: Option<String>,
        /// Keep the window open as a window of the new session; otherwise
        /// it closes once the session has its programs.
        keep_open: bool,
        /// Another name for the window, and so for the session, set before
        /// the hand-over.
        name: Option<String>,
        /// The requester may run inside the window it names. Without it
        /// such a request is refused: attaching to the session from one of
        /// its own panes would show the session inside itself.
        nested: bool,
    },
    /// Version 3: does the requesting process run in one of the instance's
    /// plain windows? The server finds out from the peer's process id; the
    /// message carries nothing. Answered [`Response::Inside`].
    Inside,
    /// Version 4: open the windows a layout file describes. Answered
    /// [`Response::LayoutApplied`] when the last of them has opened.
    LayoutApply {
        /// The layout file, as an absolute path of at most
        /// [`MAX_LAYOUT_PATH_BYTES`]. The instance reads the file itself.
        path: OsBytes,
        /// The SHA-256 of the bytes the client read and showed the user.
        /// The instance refuses a file whose bytes hash to anything else.
        file_hash: [u8; 32],
        /// The client found the file to be one of the user's own layouts.
        /// Only a claim: the instance finds out by itself, and refuses when
        /// it finds otherwise. It never makes a file trusted.
        user: bool,
    },
    /// Version 4: the instance's open windows as the text of a layout
    /// file. Answered [`Response::LayoutSaved`].
    LayoutSave {
        /// Only the window of this name (a plain window's name, or a
        /// session window's session); `None`: every window.
        window: Option<String>,
        /// Write the program of a pane that was started with an argument
        /// list of its own.
        with_commands: bool,
    },
    /// Version 5: open a session window, as [`Request::OpenSession`] does,
    /// and show `note` in it once when it opens. Answered as an
    /// `OpenSession` is. A client that gets version 2, 3 or 4 sends the
    /// plain `OpenSession` instead ([`Request::for_version`]).
    OpenSessionNoted {
        /// The session window, exactly as [`Request::OpenSession`] carries
        /// it.
        open: OpenSessionRequest,
        /// One sentence for the new window, at most [`MAX_NOTE_BYTES`]
        /// bytes. Untrusted text: the instance cleans it before a window
        /// shows it.
        note: Option<String>,
    },
}

/// One plain window of the instance (version 3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// The window's name (the session name rule), which a hand-over
    /// proposes as the session's name.
    pub name: String,
    /// Its tabs.
    pub tabs: u32,
    /// Its panes, over all tabs.
    pub panes: u32,
    /// Its title, as programs set it: untrusted text, at most
    /// [`MAX_TITLE_BYTES`].
    pub title: String,
}

/// The version-4 request enum, frozen: what a server decodes when version
/// 4 was negotiated (the same encoding as the first eight kinds of
/// [`Request`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RequestV4 {
    Open(OpenRequest),
    Activate {
        activation_token: Option<String>,
    },
    OpenSession(OpenSessionRequest),
    Windows,
    Promote {
        window: Option<String>,
        keep_open: bool,
        name: Option<String>,
        nested: bool,
    },
    Inside,
    LayoutApply {
        path: OsBytes,
        file_hash: [u8; 32],
        user: bool,
    },
    LayoutSave {
        window: Option<String>,
        with_commands: bool,
    },
}

impl From<RequestV4> for Request {
    fn from(r: RequestV4) -> Self {
        match r {
            RequestV4::Open(o) => Self::Open(o),
            RequestV4::Activate { activation_token } => Self::Activate { activation_token },
            RequestV4::OpenSession(o) => Self::OpenSession(o),
            RequestV4::Windows => Self::Windows,
            RequestV4::Promote {
                window,
                keep_open,
                name,
                nested,
            } => Self::Promote {
                window,
                keep_open,
                name,
                nested,
            },
            RequestV4::Inside => Self::Inside,
            RequestV4::LayoutApply {
                path,
                file_hash,
                user,
            } => Self::LayoutApply {
                path,
                file_hash,
                user,
            },
            RequestV4::LayoutSave {
                window,
                with_commands,
            } => Self::LayoutSave {
                window,
                with_commands,
            },
        }
    }
}

/// The version-3 request enum, frozen: what a server decodes when version
/// 3 was negotiated (the same encoding as the first six kinds of
/// [`Request`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RequestV3 {
    Open(OpenRequest),
    Activate {
        activation_token: Option<String>,
    },
    OpenSession(OpenSessionRequest),
    Windows,
    Promote {
        window: Option<String>,
        keep_open: bool,
        name: Option<String>,
        nested: bool,
    },
    Inside,
}

impl From<RequestV3> for Request {
    fn from(r: RequestV3) -> Self {
        match r {
            RequestV3::Open(o) => Self::Open(o),
            RequestV3::Activate { activation_token } => Self::Activate { activation_token },
            RequestV3::OpenSession(o) => Self::OpenSession(o),
            RequestV3::Windows => Self::Windows,
            RequestV3::Promote {
                window,
                keep_open,
                name,
                nested,
            } => Self::Promote {
                window,
                keep_open,
                name,
                nested,
            },
            RequestV3::Inside => Self::Inside,
        }
    }
}

/// The version-2 request enum, frozen: what a server decodes when version
/// 2 was negotiated (the same encoding as the first three kinds of
/// [`Request`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RequestV2 {
    Open(OpenRequest),
    Activate { activation_token: Option<String> },
    OpenSession(OpenSessionRequest),
}

impl From<RequestV2> for Request {
    fn from(r: RequestV2) -> Self {
        match r {
            RequestV2::Open(o) => Self::Open(o),
            RequestV2::Activate { activation_token } => Self::Activate { activation_token },
            RequestV2::OpenSession(o) => Self::OpenSession(o),
        }
    }
}

/// The version-1 request enum, frozen: what a server decodes when version
/// 1 was negotiated (the same encoding as the first two kinds of
/// [`Request`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RequestV1 {
    Open(OpenRequest),
    Activate { activation_token: Option<String> },
}

impl From<RequestV1> for Request {
    fn from(r: RequestV1) -> Self {
        match r {
            RequestV1::Open(o) => Self::Open(o),
            RequestV1::Activate { activation_token } => Self::Activate { activation_token },
        }
    }
}

/// A session window to open (version 2; remote-sessions spec 8.3:
/// `OpenSession{host?, target, role, view}`), with the first pane of a new
/// session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenSessionRequest {
    /// SSH alias of the daemon's host (spec 7.2's rule); `None`: the local
    /// daemon.
    pub host: Option<String>,
    /// The session: a name or a unique prefix of one; `None`: the most
    /// recent session, or a name the daemon picks for a new one.
    pub session: Option<String>,
    /// Create the session.
    pub new: bool,
    /// A tmux server through control mode (spec 11.1); `session` is then a
    /// tmux session name.
    pub tmux: bool,
    /// Attach read-only (role `ReadOnly`).
    pub read_only: bool,
    /// Independent view (view `Independent`).
    pub independent: bool,
    /// New session: the first pane's profile.
    pub profile: Option<String>,
    /// New session: the first pane's directory, as the user wrote it for a
    /// remote host or made absolute for the local one. The daemon checks
    /// it; the server makes no file-system access for it.
    pub working_directory: Option<OsBytes>,
    /// New session: the first pane's program (`-- ARGV`); empty uses the
    /// profile's.
    pub command: Vec<OsBytes>,
    /// As [`OpenRequest::activation_token`].
    pub activation_token: Option<String>,
}

/// A window or tab to open.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRequest {
    /// `-e` command line; empty uses the profile's program.
    pub command: Vec<OsBytes>,
    /// `--working-directory`, else the launching process's current
    /// directory (absolute).
    pub working_directory: Option<OsBytes>,
    /// `--profile NAME`.
    pub profile: Option<String>,
    /// `--tab` given; `None` follows `instance.open`.
    pub as_tab: Option<bool>,
    /// `XDG_ACTIVATION_TOKEN` (Wayland) or `DESKTOP_STARTUP_ID` (X11) from
    /// the client's environment, so the compositor lets the window take
    /// focus. Never any other environment variable.
    pub activation_token: Option<String>,
}

/// The server's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    /// Opened (or activated).
    Done,
    /// Refused or failed, with a message the client prints.
    Failed(String),
    /// Version 3, to [`Request::Windows`]: the instance's plain windows.
    Windows(Vec<WindowInfo>),
    /// Version 3, to [`Request::Promote`]: the window was handed over;
    /// this is the session's name.
    Promoted(String),
    /// Version 3, to [`Request::Inside`]: whether the requesting process
    /// runs in one of the instance's plain windows.
    Inside(bool),
    /// Version 4, to [`Request::LayoutApply`]: what became of the layout,
    /// window by window. Also the answer when nothing was opened (the file
    /// has errors, is not trusted, is not the file the client read): the
    /// report says which.
    LayoutApplied(LayoutReport),
    /// Version 4, to [`Request::LayoutSave`]: the layout's text, or that no
    /// window has the name asked for.
    LayoutSaved(LayoutSaved),
}

/// Why IPC failed. Every failure except `Incompatible` from a reachable
/// server makes the client start its own process.
#[derive(Debug)]
pub enum IpcError {
    /// No instance is listening.
    NoInstance,
    /// The endpoint exists but the server did not answer in time.
    Unresponsive,
    /// The endpoint's owner is not this user, or its directory is not
    /// private (never connected to; logged).
    Untrusted(String),
    /// A frame broke a cap or did not decode.
    Protocol(String),
    /// Different protocol or application versions.
    Incompatible,
    /// I/O.
    Io(std::io::Error),
    /// No single-instance mode here: unsupported platform, no
    /// `XDG_RUNTIME_DIR`, or a runtime directory that is not private.
    Unsupported,
    /// [`Listener::bind`]: another instance holds the endpoint (it may be
    /// starting, running or stopped); connect to it instead.
    InstanceRunning,
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let product = crabitty_brand::PRODUCT_NAME;
        match self {
            Self::NoInstance => write!(f, "{product} is not running"),
            Self::Unresponsive => write!(f, "the running {product} did not answer"),
            Self::Untrusted(m) => write!(f, "refusing an endpoint not owned by this user: {m}"),
            Self::Protocol(m) => write!(f, "protocol error: {m}"),
            Self::Incompatible => write!(f, "the running {product} is a different version"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Unsupported => write!(
                f,
                "a running {product} cannot be reached from here on this system"
            ),
            Self::InstanceRunning => write!(f, "another {product} is running already"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<std::io::Error> for IpcError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl IpcError {
    /// A read or write timeout, or the peer closing early, while talking
    /// to a server: the client treats it as unresponsive.
    fn for_client(self) -> Self {
        use std::io::ErrorKind as K;
        match self {
            Self::Io(e) if matches!(e.kind(), K::WouldBlock | K::TimedOut) => Self::Unresponsive,
            Self::Io(e) if e.kind() == K::UnexpectedEof => Self::Protocol(format!(
                "the running {} closed the connection",
                crabitty_brand::PRODUCT_NAME
            )),
            other => other,
        }
    }
}

/// Writes one frame.
pub fn write_frame<T: Serialize>(w: &mut impl Write, msg: &T) -> Result<(), IpcError> {
    let body = postcard::to_stdvec(msg).map_err(|e| IpcError::Protocol(e.to_string()))?;
    let n = u32::try_from(body.len())
        .ok()
        .filter(|n| (1..=MAX_FRAME_BYTES).contains(n))
        .ok_or_else(|| IpcError::Protocol("frame too large".into()))?;
    // One write, so a frame is never split across two segments by us.
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&n.to_le_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame)?;
    w.flush()?;
    Ok(())
}

/// Reads one frame (the caller bounds the time: a read timeout or a
/// deadline on the stream). The body must decode exactly: trailing bytes
/// are a protocol error.
pub fn read_frame<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> Result<T, IpcError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len);
    if !(1..=MAX_FRAME_BYTES).contains(&n) {
        return Err(IpcError::Protocol(format!("frame length {n}")));
    }
    let mut body = vec![0u8; n as usize];
    r.read_exact(&mut body)?;
    decode_body(&body)
}

fn decode_body<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, IpcError> {
    match postcard::take_from_bytes(body) {
        Ok((value, [])) => Ok(value),
        Ok((_, rest)) => Err(IpcError::Protocol(format!(
            "{} trailing bytes in a frame",
            rest.len()
        ))),
        Err(e) => Err(IpcError::Protocol(e.to_string())),
    }
}

/// The version a server speaking `MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION`
/// chooses for a client offering `offered`: the highest common one.
pub fn negotiate(offered: &[u16]) -> Option<u16> {
    offered
        .iter()
        .copied()
        .filter(|v| (MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(v))
        .max()
}

/// Reads the request frame as the negotiated `version` defines it.
pub(crate) fn read_request(r: &mut impl Read, version: u16) -> Result<Request, IpcError> {
    match version {
        1 => read_frame::<RequestV1>(r).map(Request::from),
        2 => read_frame::<RequestV2>(r).map(Request::from),
        3 => read_frame::<RequestV3>(r).map(Request::from),
        4 => read_frame::<RequestV4>(r).map(Request::from),
        _ => read_frame::<Request>(r),
    }
}

impl ClientHello {
    /// This build's hello: every version from [`MIN_PROTOCOL_VERSION`] to
    /// [`PROTOCOL_VERSION`].
    pub fn current(app_version: &str) -> Self {
        Self {
            magic: MAGIC,
            versions: (MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).collect(),
            app_version: app_version.to_owned(),
        }
    }

    /// Checks the magic and the caps (server side).
    pub fn check(&self) -> Result<(), IpcError> {
        if self.magic != MAGIC {
            return Err(IpcError::Protocol("bad magic".into()));
        }
        if self.versions.is_empty()
            || self.versions.len() > MAX_VERSIONS
            || self.app_version.len() > MAX_APP_VERSION_BYTES
        {
            return Err(IpcError::Protocol("hello over a size cap".into()));
        }
        Ok(())
    }
}

impl OpenRequest {
    /// Checks every cap (both sides: the client before sending, the server
    /// before acting).
    pub fn check(&self) -> Result<(), IpcError> {
        let too_long = |b: &OsBytes| b.0.len() > MAX_ARG_BYTES;
        if self.command.len() > MAX_ARGS
            || self.command.iter().any(too_long)
            || self.working_directory.as_ref().is_some_and(too_long)
            || self
                .profile
                .as_ref()
                .is_some_and(|p| p.len() > MAX_PROFILE_BYTES)
            || self
                .activation_token
                .as_ref()
                .is_some_and(|t| t.len() > MAX_TOKEN_BYTES)
        {
            return Err(IpcError::Protocol("request over a size cap".into()));
        }
        Ok(())
    }
}

impl OpenSessionRequest {
    /// Checks every cap (both sides).
    pub fn check(&self) -> Result<(), IpcError> {
        let too_long = |b: &OsBytes| b.0.len() > MAX_ARG_BYTES;
        let over = |s: &Option<String>, max: usize| s.as_ref().is_some_and(|s| s.len() > max);
        if over(&self.host, MAX_HOST_BYTES)
            || over(&self.session, MAX_SESSION_NAME_BYTES)
            || over(&self.profile, MAX_PROFILE_BYTES)
            || over(&self.activation_token, MAX_TOKEN_BYTES)
            || self.working_directory.as_ref().is_some_and(too_long)
            || self.command.len() > MAX_ARGS
            || self.command.iter().any(too_long)
        {
            return Err(IpcError::Protocol("request over a size cap".into()));
        }
        Ok(())
    }
}

impl Request {
    /// Checks the caps of the request's fields.
    pub fn check(&self) -> Result<(), IpcError> {
        match self {
            Self::Open(o) => o.check(),
            Self::OpenSession(o) => o.check(),
            Self::OpenSessionNoted { open, note } => {
                if note.as_ref().is_some_and(|n| n.len() > MAX_NOTE_BYTES) {
                    return Err(IpcError::Protocol("request over a size cap".into()));
                }
                open.check()
            }
            Self::Activate { .. } | Self::Windows | Self::Inside => Ok(()),
            Self::Promote { window, name, .. } => {
                let over = |s: &Option<String>| {
                    s.as_ref().is_some_and(|s| s.len() > MAX_WINDOW_NAME_BYTES)
                };
                if over(window) || over(name) {
                    return Err(IpcError::Protocol("request over a size cap".into()));
                }
                Ok(())
            }
            Self::LayoutApply { path, .. } => {
                if path.0.len() > MAX_LAYOUT_PATH_BYTES {
                    return Err(IpcError::Protocol("request over a size cap".into()));
                }
                Ok(())
            }
            Self::LayoutSave { window, .. } => {
                if window
                    .as_ref()
                    .is_some_and(|w| w.len() > MAX_WINDOW_NAME_BYTES)
                {
                    return Err(IpcError::Protocol("request over a size cap".into()));
                }
                Ok(())
            }
        }
    }

    /// How long the client waits for the answer to this request.
    #[must_use]
    pub fn response_timeout(&self) -> Duration {
        match self {
            Self::Promote { .. } => PROMOTE_RESPONSE_TIMEOUT,
            Self::LayoutApply { .. } => LAYOUT_RESPONSE_TIMEOUT,
            Self::LayoutSave { .. } => LAYOUT_SAVE_RESPONSE_TIMEOUT,
            _ => RESPONSE_TIMEOUT,
        }
    }

    /// The oldest protocol version that has this request kind.
    #[must_use]
    pub fn min_version(&self) -> u16 {
        match self {
            Self::Open(_) | Self::Activate { .. } => 1,
            Self::OpenSession(_) => 2,
            Self::Windows | Self::Promote { .. } | Self::Inside => 3,
            Self::LayoutApply { .. } | Self::LayoutSave { .. } => 4,
            Self::OpenSessionNoted { .. } => 5,
        }
    }

    /// What a client sends when the server chose `version`: this request
    /// when that version has its kind ([`Request::min_version`]); under
    /// versions 2 to 4 a [`Request::OpenSessionNoted`] becomes the plain
    /// [`Request::OpenSession`] without its note (the window opens, the
    /// note is lost, as before version 5); `None` when the version cannot
    /// carry the request at all.
    #[must_use]
    pub fn for_version(&self, version: u16) -> Option<Cow<'_, Self>> {
        if !(MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version) {
            return None;
        }
        if version >= self.min_version() {
            return Some(Cow::Borrowed(self));
        }
        match self {
            Self::OpenSessionNoted { open, .. } if version >= 2 => {
                Some(Cow::Owned(Self::OpenSession(open.clone())))
            }
            _ => None,
        }
    }
}

impl Response {
    /// Checks the caps of an answer (the client, before it believes one).
    pub fn check(&self) -> Result<(), IpcError> {
        let ok = match self {
            Self::Done | Self::Inside(_) => true,
            Self::Failed(m) => m.len() <= MAX_ARG_BYTES,
            Self::Windows(list) => {
                list.len() <= MAX_WINDOWS
                    && list
                        .iter()
                        .all(|w| window_name_is_valid(&w.name) && w.title.len() <= MAX_TITLE_BYTES)
            }
            Self::Promoted(name) => window_name_is_valid(name),
            Self::LayoutApplied(report) => report.fits(),
            Self::LayoutSaved(saved) => saved.fits(),
        };
        if ok {
            Ok(())
        } else {
            Err(IpcError::Protocol("answer over a size cap".into()))
        }
    }

    /// The answer the server sends: a window list cut to [`MAX_WINDOWS`]
    /// entries and each title to [`MAX_TITLE_BYTES`] (at a character
    /// boundary), so that it always fits a frame and passes
    /// [`Response::check`]. Entries whose name breaks the name rule are
    /// left out. A layout report is cut to its caps in the same way; a
    /// saved layout longer than [`MAX_LAYOUT_TEXT_BYTES`] cannot be cut
    /// (half a layout file is not a layout file) and becomes
    /// [`Response::Failed`].
    #[must_use]
    pub fn bounded(self) -> Self {
        match self {
            Self::Windows(mut list) => {
                list.retain(|w| window_name_is_valid(&w.name));
                list.truncate(MAX_WINDOWS);
                for w in &mut list {
                    if w.title.len() > MAX_TITLE_BYTES {
                        let mut end = MAX_TITLE_BYTES;
                        while !w.title.is_char_boundary(end) {
                            end -= 1;
                        }
                        w.title.truncate(end);
                    }
                }
                Self::Windows(list)
            }
            Self::LayoutApplied(report) => Self::LayoutApplied(report.bounded()),
            Self::LayoutSaved(saved) if !saved.fits() => {
                Self::Failed(server::LAYOUT_TOO_LONG.to_owned())
            }
            other => other,
        }
    }
}

impl OsBytes {
    /// The wire form of an OS string (lossless on both platforms).
    pub fn from_os_str(s: &OsStr) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            Self(s.as_bytes().to_vec())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt as _;
            Self(s.encode_wide().flat_map(u16::to_le_bytes).collect())
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self(s.to_string_lossy().into_owned().into_bytes())
        }
    }

    /// Back to an OS string. `None` for bytes no OS string of this
    /// platform has: an odd length on Windows. Interior NULs are rejected
    /// by request validation, not here.
    pub fn to_os_string(&self) -> Option<OsString> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            Some(OsString::from_vec(self.0.clone()))
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            if !self.0.len().is_multiple_of(2) {
                return None;
            }
            let wide: Vec<u16> = self
                .0
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            Some(OsString::from_wide(&wide))
        }
        #[cfg(not(any(unix, windows)))]
        {
            String::from_utf8(self.0.clone()).ok().map(OsString::from)
        }
    }
}

/// 16 hex digits of the 64-bit FNV-1a hash of a display name (spec 10.2:
/// two desktop sessions of the same user do not share an instance).
pub fn display_key(display: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in display {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// The start of the name of a per-host folder under the state folder.
pub const RUN_PREFIX: &str = "run-";

/// The folder under the state folder `state` (`<state home>/<DIR_NAME>`)
/// that holds the sockets of a user without a runtime folder on the host
/// named `host`: `run-<key>`, `<key>` being [`display_key`] of the name.
/// The session daemon and the single-instance endpoint share
/// it.
pub fn state_run_dir(state: &Path, host: &[u8]) -> PathBuf {
    state.join(format!("{RUN_PREFIX}{}", display_key(host)))
}

/// This host's name, as the `run-<key>` folder under the state folder is
/// named after it ([`state_run_dir`]).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn host_name() -> Vec<u8> {
    sys::host_name()
}

/// Where the endpoint lives for this user and desktop session (spec
/// section 10.2): Linux and macOS
/// `$XDG_RUNTIME_DIR/<DIR_NAME>/instance-<key>.sock`,
/// where `<key>` is [`display_key`] of `WAYLAND_DISPLAY`, else `DISPLAY`;
/// without an absolute `XDG_RUNTIME_DIR` (macOS) the same file name in
/// [`state_run_dir`] of the state folder and this host's name;
/// Windows `\\.\pipe\<DIR_NAME>-instance-<user SID>-<session id>`.
///
/// [`IpcError::Unsupported`] without a runtime folder and without a home
/// (no `/tmp` fallback), and on other platforms.
pub fn endpoint() -> Result<PathBuf, IpcError> {
    endpoint_from(&|k| std::env::var_os(k))
}

/// [`endpoint`] with an explicit environment lookup (tests; Linux and
/// macOS read `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY` and `DISPLAY`, and
/// without a runtime folder `XDG_STATE_HOME` and `HOME`; Windows reads
/// nothing from it).
pub fn endpoint_from(env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, IpcError> {
    sys::endpoint_from(env)
}

/// The activation token for the window the server opens: Wayland's
/// `XDG_ACTIVATION_TOKEN`, else X11's `DESKTOP_STARTUP_ID`, when present,
/// at most [`MAX_TOKEN_BYTES`] and free of control characters. No other
/// variable of the client's environment is ever sent.
pub fn activation_token_from_env() -> Option<String> {
    activation_token_from(&|k| std::env::var_os(k))
}

/// [`activation_token_from_env`] with an explicit lookup (tests).
pub fn activation_token_from(env: &dyn Fn(&str) -> Option<OsString>) -> Option<String> {
    ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .iter()
        .filter_map(|k| env(k))
        .filter_map(|v| v.into_string().ok())
        .find(|v| request::token_is_valid(v))
}

/// The server side: bound early (before the toolkit starts, so a second
/// launch during start-up queues instead of racing), accepted on its own
/// thread after the first frame ([`Listener::serve`]). Dropping it before
/// `serve` removes the endpoint.
#[derive(Debug)]
pub struct Listener {
    sys: sys::SysListener,
    endpoint: PathBuf,
}

impl Listener {
    /// Binds [`endpoint`].
    ///
    /// Linux: creates `$XDG_RUNTIME_DIR/<DIR_NAME>` with mode 0700 and
    /// refuses ([`IpcError::Untrusted`]) unless it is a real directory
    /// owned by this user with no group or other permissions; takes an
    /// exclusive `flock` on `instance-<key>.lock` next to the socket for
    /// the server's lifetime (held: [`IpcError::InstanceRunning`]), so two
    /// launches racing at start-up end with one server; removes a socket
    /// left by a crashed instance only after a connect to it was refused.
    ///
    /// Windows: creates the first instance of the pipe with
    /// `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS` and a
    /// DACL granting the user's SID only; an existing pipe of that name is
    /// [`IpcError::InstanceRunning`].
    pub fn bind() -> Result<Self, IpcError> {
        Self::bind_at(&endpoint()?)
    }

    /// [`Listener::bind`] at an explicit endpoint (tests).
    pub fn bind_at(endpoint: &Path) -> Result<Self, IpcError> {
        Ok(Self {
            sys: sys::SysListener::bind(endpoint)?,
            endpoint: endpoint.to_path_buf(),
        })
    }

    /// The endpoint this listener is bound to.
    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    /// Starts the accept thread. `wake` is called (from that thread) after
    /// each request is queued; the shell passes a closure around its
    /// `Waker`, and its UI thread then drains [`Server::try_next`].
    /// `app_version` is this build's version: clients of another version
    /// get [`ServerHello::Incompatible`].
    pub fn serve(
        self,
        app_version: &str,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Server, IpcError> {
        self.serve_with(app_version, ServeOptions::default(), wake)
    }

    /// [`Listener::serve`] with options. With [`ServeOptions::sessions`]
    /// the server queues version-2 `OpenSession` requests for
    /// [`Server::try_next_session`]; without it (what [`Listener::serve`]
    /// does) it answers them at once with [`Response::Failed`] ("session
    /// windows cannot be opened on this system").
    pub fn serve_with(
        self,
        app_version: &str,
        options: ServeOptions,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Server, IpcError> {
        server::Server::start(
            self.sys,
            self.endpoint,
            app_version,
            options,
            Box::new(wake),
        )
    }
}

/// The client side: connects to [`endpoint`], says hello, sends `request`,
/// returns the response.
///
/// Errors: [`IpcError::NoInstance`] when nothing listens (become the
/// instance); [`IpcError::Unsupported`] without single-instance support;
/// anything else means "start a separate process" (print one warning). A
/// request newer than the version the server chose is sent as
/// [`Request::for_version`] makes it (a session window's note is left out
/// for a server older than version 5); one that version cannot carry
/// ([`Request::min_version`]) is [`IpcError::Incompatible`] without being
/// sent.
/// Windows: before sending the request, verifies that the pipe's server
/// runs as this user at this integrity level and calls
/// `AllowSetForegroundWindow` for it.
pub fn connect(request: &Request, app_version: &str) -> Result<Response, IpcError> {
    connect_at(&endpoint()?, request, app_version)
}

/// [`connect`] at an explicit endpoint (tests).
pub fn connect_at(
    endpoint: &Path,
    request: &Request,
    app_version: &str,
) -> Result<Response, IpcError> {
    request.check()?;
    let start = Instant::now();
    let mut conn = sys::connect(endpoint, start + HELLO_TIMEOUT)?;
    conn.set_deadline(start + HELLO_TIMEOUT);
    let exchange = (|| {
        write_frame(&mut conn, &ClientHello::current(app_version))?;
        let sent = match read_frame::<ServerHello>(&mut conn)? {
            ServerHello::Accept {
                version,
                app_version: v,
                pid,
            } if v == app_version => {
                let Some(sent) = request.for_version(version) else {
                    return Err(IpcError::Incompatible);
                };
                conn.server_accepted(pid)?;
                sent
            }
            ServerHello::Accept { .. } | ServerHello::Incompatible => {
                return Err(IpcError::Incompatible);
            }
        };
        conn.set_deadline(Instant::now() + sent.response_timeout());
        write_frame(&mut conn, &*sent)?;
        let response: Response = read_frame(&mut conn)?;
        response.check()?;
        Ok(response)
    })();
    exchange.map_err(IpcError::for_client)
}

/// Fuzz entry (spec 10.5 and 21): decodes `data` as the server reads it,
/// a [`ClientHello`] frame then a [`Request`] frame (at the version the
/// hello negotiates, else the newest), and validates both. Never panics.
/// Not part of the API.
#[doc(hidden)]
pub fn fuzz_server_input(data: &[u8]) {
    let mut r = data;
    let mut version = PROTOCOL_VERSION;
    if let Ok(hello) = read_frame::<ClientHello>(&mut r)
        && hello.check().is_ok()
    {
        version = negotiate(&hello.versions).unwrap_or(PROTOCOL_VERSION);
    }
    if let Ok(req) = read_request(&mut r, version) {
        let _ = request::validate(req);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        let hello = ClientHello::current("0.0.0");
        write_frame(&mut buf, &hello).unwrap();
        let req = Request::Open(OpenRequest {
            command: vec![OsBytes(b"htop".to_vec())],
            as_tab: Some(true),
            ..OpenRequest::default()
        });
        write_frame(&mut buf, &req).unwrap();
        let mut r = buf.as_slice();
        assert_eq!(read_frame::<ClientHello>(&mut r).unwrap(), hello);
        assert_eq!(read_frame::<Request>(&mut r).unwrap(), req);
        assert!(r.is_empty());
    }

    #[test]
    fn hostile_frames_are_refused() {
        let mut big = (MAX_FRAME_BYTES + 1).to_le_bytes().to_vec();
        big.extend([0; 8]);
        assert!(matches!(
            read_frame::<Request>(&mut big.as_slice()),
            Err(IpcError::Protocol(_))
        ));
        let zero = 0u32.to_le_bytes();
        assert!(matches!(
            read_frame::<Request>(&mut zero.as_slice()),
            Err(IpcError::Protocol(_))
        ));
        let mut junk = 3u32.to_le_bytes().to_vec();
        junk.extend([0xff, 0xff, 0xff]);
        assert!(read_frame::<Request>(&mut junk.as_slice()).is_err());
        let req = OpenRequest {
            command: vec![OsBytes(vec![b'a'; MAX_ARG_BYTES + 1])],
            ..OpenRequest::default()
        };
        assert!(req.check().is_err());
    }

    #[test]
    fn version_2_keeps_the_version_1_encodings() {
        let open = Request::Open(OpenRequest {
            command: vec![OsBytes(b"htop".to_vec())],
            profile: Some("fish".into()),
            ..OpenRequest::default()
        });
        let v1_open = RequestV1::Open(OpenRequest {
            command: vec![OsBytes(b"htop".to_vec())],
            profile: Some("fish".into()),
            ..OpenRequest::default()
        });
        assert_eq!(
            postcard::to_stdvec(&open).unwrap(),
            postcard::to_stdvec(&v1_open).unwrap()
        );
        let act = Request::Activate {
            activation_token: Some("t".into()),
        };
        let v1_act = RequestV1::Activate {
            activation_token: Some("t".into()),
        };
        assert_eq!(
            postcard::to_stdvec(&act).unwrap(),
            postcard::to_stdvec(&v1_act).unwrap()
        );
        // Each decodes under both versions to the same request.
        for r in [open, act] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &r).unwrap();
            assert_eq!(read_request(&mut buf.as_slice(), 1).unwrap(), r);
            assert_eq!(read_request(&mut buf.as_slice(), 2).unwrap(), r);
        }
        // OpenSession exists only in version 2.
        let s = Request::OpenSession(OpenSessionRequest::default());
        let mut buf = Vec::new();
        write_frame(&mut buf, &s).unwrap();
        assert!(read_request(&mut buf.as_slice(), 1).is_err());
        assert_eq!(read_request(&mut buf.as_slice(), 2).unwrap(), s);
        assert_eq!(s.min_version(), 2);
    }

    fn promote() -> Request {
        Request::Promote {
            window: Some("default-1".into()),
            keep_open: true,
            name: Some("work".into()),
            nested: false,
        }
    }

    #[test]
    fn version_3_keeps_the_older_encodings() {
        let open = Request::Open(OpenRequest {
            command: vec![OsBytes(b"htop".to_vec())],
            ..OpenRequest::default()
        });
        let act = Request::Activate {
            activation_token: Some("t".into()),
        };
        let session = Request::OpenSession(OpenSessionRequest {
            session: Some("work".into()),
            ..OpenSessionRequest::default()
        });
        let v2 = [
            RequestV2::Open(OpenRequest {
                command: vec![OsBytes(b"htop".to_vec())],
                ..OpenRequest::default()
            }),
            RequestV2::Activate {
                activation_token: Some("t".into()),
            },
            RequestV2::OpenSession(OpenSessionRequest {
                session: Some("work".into()),
                ..OpenSessionRequest::default()
            }),
        ];
        for (new, old) in [open, act, session].into_iter().zip(v2) {
            assert_eq!(
                postcard::to_stdvec(&new).unwrap(),
                postcard::to_stdvec(&old).unwrap()
            );
            let mut buf = Vec::new();
            write_frame(&mut buf, &new).unwrap();
            assert_eq!(read_request(&mut buf.as_slice(), 2).unwrap(), new);
            assert_eq!(read_request(&mut buf.as_slice(), 3).unwrap(), new);
        }
        // The new kinds exist only in version 3.
        for r in [Request::Windows, promote(), Request::Inside] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &r).unwrap();
            assert!(read_request(&mut buf.as_slice(), 1).is_err(), "{r:?}");
            assert!(read_request(&mut buf.as_slice(), 2).is_err(), "{r:?}");
            assert_eq!(read_request(&mut buf.as_slice(), 3).unwrap(), r);
            assert_eq!(r.min_version(), 3);
        }
        // The answers of versions 1 and 2 keep their encodings.
        assert_eq!(postcard::to_stdvec(&Response::Done).unwrap(), [0]);
        assert_eq!(
            postcard::to_stdvec(&Response::Failed("x".into())).unwrap(),
            [1, 1, b'x']
        );
    }

    #[test]
    fn the_new_requests_and_answers_round_trip() {
        for r in [
            Request::Windows,
            promote(),
            Request::Promote {
                window: None,
                keep_open: false,
                name: None,
                nested: true,
            },
            Request::Inside,
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &r).unwrap();
            assert_eq!(read_frame::<Request>(&mut buf.as_slice()).unwrap(), r);
        }
        // Appended after the hand-over: the kinds before it keep their
        // encodings.
        assert_eq!(
            postcard::to_stdvec(&Request::Inside).unwrap(),
            [5],
            "the sixth kind"
        );
        assert_eq!(
            postcard::to_stdvec(&Response::Inside(true)).unwrap(),
            [4, 1],
            "the fifth answer"
        );
        assert!(Request::Inside.check().is_ok());
        assert_eq!(Request::Inside.response_timeout(), RESPONSE_TIMEOUT);
        assert_eq!(
            postcard::to_stdvec(&Request::Windows).unwrap(),
            [3],
            "the fourth kind"
        );
        assert_eq!(
            postcard::to_stdvec(&promote()).unwrap(),
            [&[4, 1, 9][..], b"default-1", &[1, 1, 4], b"work", &[0]].concat()
        );
        for a in [
            Response::Windows(Vec::new()),
            Response::Windows(vec![
                WindowInfo {
                    name: "default-1".into(),
                    tabs: 2,
                    panes: 3,
                    title: "vim".into(),
                },
                WindowInfo {
                    name: "fish-2".into(),
                    tabs: 1,
                    panes: 1,
                    title: String::new(),
                },
            ]),
            Response::Promoted("default-1".into()),
            Response::Inside(true),
            Response::Inside(false),
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &a).unwrap();
            assert_eq!(read_frame::<Response>(&mut buf.as_slice()).unwrap(), a);
            assert!(a.check().is_ok(), "{a:?}");
        }
    }

    fn layout_apply() -> Request {
        Request::LayoutApply {
            path: OsBytes(b"/home/u/dev.toml".to_vec()),
            file_hash: [7; 32],
            user: true,
        }
    }

    fn layout_save() -> Request {
        Request::LayoutSave {
            window: Some("default-1".into()),
            with_commands: true,
        }
    }

    #[test]
    fn version_4_keeps_the_older_encodings() {
        let older = [
            (
                Request::Open(OpenRequest {
                    command: vec![OsBytes(b"htop".to_vec())],
                    ..OpenRequest::default()
                }),
                RequestV3::Open(OpenRequest {
                    command: vec![OsBytes(b"htop".to_vec())],
                    ..OpenRequest::default()
                }),
            ),
            (
                Request::Activate {
                    activation_token: Some("t".into()),
                },
                RequestV3::Activate {
                    activation_token: Some("t".into()),
                },
            ),
            (
                Request::OpenSession(OpenSessionRequest {
                    session: Some("work".into()),
                    ..OpenSessionRequest::default()
                }),
                RequestV3::OpenSession(OpenSessionRequest {
                    session: Some("work".into()),
                    ..OpenSessionRequest::default()
                }),
            ),
            (Request::Windows, RequestV3::Windows),
            (
                promote(),
                RequestV3::Promote {
                    window: Some("default-1".into()),
                    keep_open: true,
                    name: Some("work".into()),
                    nested: false,
                },
            ),
            (Request::Inside, RequestV3::Inside),
        ];
        for (new, old) in older {
            assert_eq!(
                postcard::to_stdvec(&new).unwrap(),
                postcard::to_stdvec(&old).unwrap()
            );
            let mut buf = Vec::new();
            write_frame(&mut buf, &new).unwrap();
            assert_eq!(read_request(&mut buf.as_slice(), 3).unwrap(), new);
            assert_eq!(read_request(&mut buf.as_slice(), 4).unwrap(), new);
        }
        // The layout kinds exist only in version 4.
        for r in [layout_apply(), layout_save()] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &r).unwrap();
            for older in 1..=3 {
                assert!(
                    read_request(&mut buf.as_slice(), older).is_err(),
                    "{r:?} under version {older}"
                );
            }
            assert_eq!(read_request(&mut buf.as_slice(), 4).unwrap(), r);
            assert_eq!(read_frame::<Request>(&mut buf.as_slice()).unwrap(), r);
            assert_eq!(r.min_version(), 4);
            assert!(r.check().is_ok());
        }
        // Appended: the seventh and eighth kinds, the sixth and seventh
        // answers.
        assert_eq!(
            postcard::to_stdvec(&layout_apply()).unwrap(),
            [&[6, 16][..], b"/home/u/dev.toml", &[7; 32], &[1]].concat()
        );
        assert_eq!(
            postcard::to_stdvec(&layout_save()).unwrap(),
            [&[7, 1, 9][..], b"default-1", &[1]].concat()
        );
        assert_eq!(
            postcard::to_stdvec(&Response::LayoutApplied(LayoutReport::default())).unwrap(),
            [5, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            postcard::to_stdvec(&Response::LayoutSaved(LayoutSaved::NoWindow)).unwrap(),
            [6, 1]
        );
        // The answers of version 3 keep theirs.
        assert_eq!(
            postcard::to_stdvec(&Response::Inside(true)).unwrap(),
            [4, 1]
        );
    }

    #[test]
    fn layout_request_caps_and_waits() {
        let long = Request::LayoutApply {
            path: OsBytes(vec![b'a'; MAX_LAYOUT_PATH_BYTES + 1]),
            file_hash: [0; 32],
            user: false,
        };
        assert!(long.check().is_err());
        let most = Request::LayoutApply {
            path: OsBytes(vec![b'a'; MAX_LAYOUT_PATH_BYTES]),
            file_hash: [0; 32],
            user: false,
        };
        assert!(most.check().is_ok());
        let named = Request::LayoutSave {
            window: Some("n".repeat(MAX_WINDOW_NAME_BYTES + 1)),
            with_commands: false,
        };
        assert!(named.check().is_err());
        assert_eq!(layout_apply().response_timeout(), LAYOUT_RESPONSE_TIMEOUT);
        assert_eq!(
            layout_save().response_timeout(),
            LAYOUT_SAVE_RESPONSE_TIMEOUT
        );
        assert!(LAYOUT_REPLY_TIMEOUT < LAYOUT_RESPONSE_TIMEOUT);
        assert!(LAYOUT_SAVE_REPLY_TIMEOUT < LAYOUT_SAVE_RESPONSE_TIMEOUT);
    }

    #[test]
    fn promote_and_answer_caps() {
        assert!(promote().check().is_ok());
        let long = "n".repeat(MAX_WINDOW_NAME_BYTES + 1);
        for bad in [
            Request::Promote {
                window: Some(long.clone()),
                keep_open: true,
                name: None,
                nested: false,
            },
            Request::Promote {
                window: None,
                keep_open: true,
                name: Some(long.clone()),
                nested: false,
            },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        assert_eq!(promote().response_timeout(), PROMOTE_RESPONSE_TIMEOUT);
        assert_eq!(Request::Windows.response_timeout(), RESPONSE_TIMEOUT);
        assert!(PROMOTE_REPLY_TIMEOUT < PROMOTE_RESPONSE_TIMEOUT);

        let window = |name: &str, title: String| WindowInfo {
            name: name.into(),
            tabs: 1,
            panes: 1,
            title,
        };
        // Answers a client refuses.
        for bad in [
            Response::Failed("m".repeat(MAX_ARG_BYTES + 1)),
            Response::Promoted(long.clone()),
            Response::Promoted("a b".into()),
            Response::Promoted(String::new()),
            Response::Windows(vec![window("a/b", String::new())]),
            Response::Windows(vec![window("a", "t".repeat(MAX_TITLE_BYTES + 1))]),
            Response::Windows(vec![window("a", String::new()); MAX_WINDOWS + 1]),
        ] {
            assert!(bad.check().is_err());
        }
        // What the server sends is cut to the caps and fits a frame.
        let mut many = vec![window("a", "\u{e9}".repeat(MAX_TITLE_BYTES)); MAX_WINDOWS + 7];
        many.push(window("not a name", String::new()));
        let cut = Response::Windows(many).bounded();
        assert!(cut.check().is_ok());
        let Response::Windows(list) = &cut else {
            panic!("{cut:?}")
        };
        assert_eq!(list.len(), MAX_WINDOWS);
        assert_eq!(list[0].title.len(), MAX_TITLE_BYTES);
        assert!(list[0].title.chars().all(|c| c == '\u{e9}'));
        let mut buf = Vec::new();
        write_frame(&mut buf, &cut).unwrap();
        assert_eq!(read_frame::<Response>(&mut buf.as_slice()).unwrap(), cut);
    }

    // Broken, this would show the client not offering version 5, or the
    // server choosing a version it does not speak.
    #[test]
    fn negotiation_picks_the_highest_common_version() {
        assert_eq!(ClientHello::current("x").versions, [1, 2, 3, 4, 5]);
        assert_eq!(negotiate(&[1]), Some(1));
        assert_eq!(negotiate(&[1, 2]), Some(2));
        assert_eq!(negotiate(&[2, 1, 7]), Some(2));
        assert_eq!(negotiate(&[1, 2, 3]), Some(3));
        assert_eq!(negotiate(&[3, 4]), Some(4));
        assert_eq!(negotiate(&[1, 2, 3, 4]), Some(4));
        assert_eq!(negotiate(&[4, 5]), Some(5));
        assert_eq!(negotiate(&[5, 6]), Some(5));
        assert_eq!(negotiate(&[6, 7]), None);
        assert_eq!(negotiate(&[0]), None);
        assert_eq!(negotiate(&[]), None);
    }

    fn noted(note: Option<&str>) -> Request {
        Request::OpenSessionNoted {
            open: OpenSessionRequest {
                session: Some("work".into()),
                ..OpenSessionRequest::default()
            },
            note: note.map(str::to_owned),
        }
    }

    // Broken, this would show a kind of version 4 or older encoded
    // differently once version 5 exists (old servers and clients could no
    // longer read it), or the new kind decoding under an older version.
    #[test]
    fn version_5_keeps_the_older_encodings() {
        let older = [
            (
                Request::Open(OpenRequest {
                    command: vec![OsBytes(b"htop".to_vec())],
                    ..OpenRequest::default()
                }),
                RequestV4::Open(OpenRequest {
                    command: vec![OsBytes(b"htop".to_vec())],
                    ..OpenRequest::default()
                }),
            ),
            (
                Request::Activate {
                    activation_token: Some("t".into()),
                },
                RequestV4::Activate {
                    activation_token: Some("t".into()),
                },
            ),
            (
                Request::OpenSession(OpenSessionRequest {
                    session: Some("work".into()),
                    ..OpenSessionRequest::default()
                }),
                RequestV4::OpenSession(OpenSessionRequest {
                    session: Some("work".into()),
                    ..OpenSessionRequest::default()
                }),
            ),
            (Request::Windows, RequestV4::Windows),
            (
                promote(),
                RequestV4::Promote {
                    window: Some("default-1".into()),
                    keep_open: true,
                    name: Some("work".into()),
                    nested: false,
                },
            ),
            (Request::Inside, RequestV4::Inside),
            (
                layout_apply(),
                RequestV4::LayoutApply {
                    path: OsBytes(b"/home/u/dev.toml".to_vec()),
                    file_hash: [7; 32],
                    user: true,
                },
            ),
            (
                layout_save(),
                RequestV4::LayoutSave {
                    window: Some("default-1".into()),
                    with_commands: true,
                },
            ),
        ];
        for (new, old) in older {
            assert_eq!(
                postcard::to_stdvec(&new).unwrap(),
                postcard::to_stdvec(&old).unwrap()
            );
            let mut buf = Vec::new();
            write_frame(&mut buf, &new).unwrap();
            assert_eq!(read_request(&mut buf.as_slice(), 4).unwrap(), new);
            assert_eq!(read_request(&mut buf.as_slice(), 5).unwrap(), new);
        }
        // The noted kind exists only in version 5.
        for r in [noted(Some("Also open in: a phone.")), noted(None)] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &r).unwrap();
            for older in 1..=4 {
                assert!(
                    read_request(&mut buf.as_slice(), older).is_err(),
                    "{r:?} under version {older}"
                );
            }
            assert_eq!(read_request(&mut buf.as_slice(), 5).unwrap(), r);
            assert_eq!(r.min_version(), 5);
            assert!(r.check().is_ok());
            assert_eq!(r.response_timeout(), RESPONSE_TIMEOUT);
        }
        // Appended: the ninth kind, the frozen session request inside it
        // byte for byte, then the note.
        assert_eq!(
            postcard::to_stdvec(&noted(Some("hi"))).unwrap(),
            [&[8, 0, 1, 4][..], b"work", &[0; 8], &[1, 2], b"hi"].concat()
        );
        assert_eq!(
            postcard::to_stdvec(&noted(None)).unwrap(),
            [&[8, 0, 1, 4][..], b"work", &[0; 8], &[0]].concat()
        );
        let Request::OpenSessionNoted { open, .. } = noted(None) else {
            unreachable!()
        };
        let plain = postcard::to_stdvec(&Request::OpenSession(open)).unwrap();
        assert_eq!(plain[0], 2, "the third kind");
        assert_eq!(
            plain[1..],
            postcard::to_stdvec(&noted(None)).unwrap()[1..plain.len()]
        );
        // No answer was added: the newest still encodes as before.
        assert_eq!(
            postcard::to_stdvec(&Response::LayoutSaved(LayoutSaved::NoWindow)).unwrap(),
            [6, 1]
        );
    }

    // Broken, this would show a client giving up on (or sending a request
    // it cannot decode to) a server of version 2 to 4, when the window
    // could open there without its note.
    #[test]
    fn an_older_server_gets_the_session_window_without_the_note() {
        let r = noted(Some("Also open in: a phone."));
        assert!(matches!(r.for_version(5), Some(Cow::Borrowed(b)) if *b == r));
        let plain = Request::OpenSession(OpenSessionRequest {
            session: Some("work".into()),
            ..OpenSessionRequest::default()
        });
        for v in 2..=4 {
            assert_eq!(r.for_version(v).as_deref(), Some(&plain), "version {v}");
        }
        // Version 1 has no session window at all; no version past ours.
        assert!(r.for_version(1).is_none());
        assert!(r.for_version(PROTOCOL_VERSION + 1).is_none());
        assert!(r.for_version(0).is_none());
        // Every other kind: itself from its own version on, else nothing.
        for k in [
            Request::Open(OpenRequest::default()),
            plain.clone(),
            Request::Inside,
            layout_save(),
        ] {
            for v in MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION {
                let got = k.for_version(v);
                if v >= k.min_version() {
                    assert_eq!(got.as_deref(), Some(&k), "{k:?} under {v}");
                } else {
                    assert!(got.is_none(), "{k:?} under {v}");
                }
            }
        }
    }

    // Broken, this would show a client sending (or a server believing) a
    // note longer than a window keeps, or a session request over a cap
    // passing because it carries a note.
    #[test]
    fn a_note_over_the_cap_is_refused() {
        let most = "n".repeat(MAX_NOTE_BYTES);
        assert!(noted(Some(&most)).check().is_ok());
        let over = "n".repeat(MAX_NOTE_BYTES + 1);
        assert!(matches!(
            noted(Some(&over)).check(),
            Err(IpcError::Protocol(_))
        ));
        // Two-byte characters: the cap counts bytes, not characters.
        let wide = "\u{e9}".repeat(MAX_NOTE_BYTES / 2 + 1);
        assert!(noted(Some(&wide)).check().is_err());
        let bad_open = Request::OpenSessionNoted {
            open: OpenSessionRequest {
                host: Some("h".repeat(MAX_HOST_BYTES + 1)),
                ..OpenSessionRequest::default()
            },
            note: Some("fine".into()),
        };
        assert!(bad_open.check().is_err());
    }

    #[test]
    fn session_request_caps() {
        let ok = OpenSessionRequest {
            host: Some("h".repeat(MAX_HOST_BYTES)),
            session: Some("s".repeat(MAX_SESSION_NAME_BYTES)),
            ..OpenSessionRequest::default()
        };
        assert!(ok.check().is_ok());
        for bad in [
            OpenSessionRequest {
                host: Some("h".repeat(MAX_HOST_BYTES + 1)),
                ..OpenSessionRequest::default()
            },
            OpenSessionRequest {
                session: Some("s".repeat(MAX_SESSION_NAME_BYTES + 1)),
                ..OpenSessionRequest::default()
            },
            OpenSessionRequest {
                command: vec![OsBytes(vec![b'a'; MAX_ARG_BYTES + 1])],
                ..OpenSessionRequest::default()
            },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
            assert!(Request::OpenSession(bad).check().is_err());
        }
    }

    #[test]
    fn display_keys_are_stable_and_distinct() {
        assert_eq!(display_key(b""), "cbf29ce484222325");
        assert_eq!(display_key(b"a"), "af63dc4c8601ec8c");
        assert_eq!(display_key(b"wayland-1").len(), 16);
        assert_ne!(display_key(b"wayland-1"), display_key(b"wayland-0"));
        assert_ne!(display_key(b":0"), display_key(b":1"));
    }

    #[test]
    fn activation_token_only_from_the_two_variables() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        assert_eq!(
            activation_token_from(&env(&[
                ("XDG_ACTIVATION_TOKEN", "wl-123"),
                ("DESKTOP_STARTUP_ID", "x11")
            ])),
            Some("wl-123".into())
        );
        assert_eq!(
            activation_token_from(&env(&[("DESKTOP_STARTUP_ID", "x11_TIME42")])),
            Some("x11_TIME42".into())
        );
        assert_eq!(activation_token_from(&env(&[("HOME", "/root")])), None);
        // Control characters or an empty value: not sent.
        assert_eq!(
            activation_token_from(&env(&[("XDG_ACTIVATION_TOKEN", "a\nb")])),
            None
        );
        assert_eq!(
            activation_token_from(&env(&[("XDG_ACTIVATION_TOKEN", "")])),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn os_bytes_round_trip_non_utf8() {
        use std::os::unix::ffi::OsStrExt as _;
        let s = OsStr::from_bytes(b"caf\xe9");
        assert_eq!(OsBytes::from_os_str(s).to_os_string().unwrap(), s);
    }
}
