//! Single-instance IPC (`docs/specs/daily-driver.md` section 10; ADR 0126).
//!
//! A second launch connects to the running instance's per-user endpoint,
//! says hello, asks for a window or tab, and exits. Nothing listens on a
//! network: Linux uses a Unix stream socket in a private directory, Windows
//! a local named pipe whose ACL admits only the user.
//!
//! **Wire format, version 1** (frozen with this commit; changes add a new
//! version and keep answering version 1):
//! - Each message is a frame: a 4-byte little-endian length `n`
//!   (1 ≤ n ≤ [`MAX_FRAME_BYTES`]) followed by `n` bytes of postcard.
//! - The client's first frame is [`ClientHello`]: [`MAGIC`], the protocol
//!   versions it speaks, its application version. The server answers
//!   [`ServerHello`] with the chosen version, or
//!   [`ServerHello::Incompatible`]; then the client starts its own process
//!   (two builds side by side never talk across versions).
//! - Then exactly one [`Request`] and one [`Response`]; the connection
//!   closes.
//! - Every string and list has a cap ([`MAX_ARGS`], [`MAX_ARG_BYTES`]);
//!   a frame that breaks a cap or does not decode closes the connection.
//!
//! **Skeleton status.** Messages and framing are complete and tested; the
//! endpoint transport ([`Listener`], [`connect`]) returns
//! [`IpcError::Unsupported`] until work package WP-Q.

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// First field of every hello: `HMTYIPC` and a NUL.
pub const MAGIC: [u8; 8] = *b"HMTYIPC\0";

/// The protocol version this build speaks.
pub const PROTOCOL_VERSION: u16 = 1;

/// Largest frame body, in bytes.
pub const MAX_FRAME_BYTES: u32 = 256 * 1024;

/// Most command-line arguments in a request.
pub const MAX_ARGS: usize = 4096;

/// Largest single argument or path, in bytes.
pub const MAX_ARG_BYTES: usize = 32 * 1024;

/// How long the client waits for the server's hello before it treats the
/// instance as unresponsive and starts its own process.
pub const HELLO_TIMEOUT: Duration = Duration::from_millis(500);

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
}

/// A window or tab to open.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRequest {
    /// `-e` command line; empty uses the profile's program.
    pub command: Vec<OsBytes>,
    /// `--working-directory`.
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
    /// Skeleton or unsupported platform.
    Unsupported,
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoInstance => f.write_str("no running instance"),
            Self::Unresponsive => f.write_str("the running instance did not answer"),
            Self::Untrusted(m) => write!(f, "refusing an endpoint not owned by this user: {m}"),
            Self::Protocol(m) => write!(f, "protocol error: {m}"),
            Self::Incompatible => f.write_str("the running instance is a different version"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Unsupported => f.write_str("single-instance IPC is not available"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<std::io::Error> for IpcError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Writes one frame.
pub fn write_frame<T: Serialize>(w: &mut impl Write, msg: &T) -> Result<(), IpcError> {
    let body = postcard::to_stdvec(msg).map_err(|e| IpcError::Protocol(e.to_string()))?;
    let n = u32::try_from(body.len())
        .ok()
        .filter(|n| (1..=MAX_FRAME_BYTES).contains(n))
        .ok_or_else(|| IpcError::Protocol("frame too large".into()))?;
    w.write_all(&n.to_le_bytes())?;
    w.write_all(&body)?;
    w.flush()?;
    Ok(())
}

/// Reads one frame (the caller sets a read timeout on the stream).
pub fn read_frame<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> Result<T, IpcError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len);
    if !(1..=MAX_FRAME_BYTES).contains(&n) {
        return Err(IpcError::Protocol(format!("frame length {n}")));
    }
    let mut body = vec![0u8; n as usize];
    r.read_exact(&mut body)?;
    postcard::from_bytes(&body).map_err(|e| IpcError::Protocol(e.to_string()))
}

impl ClientHello {
    /// This build's hello.
    pub fn current(app_version: &str) -> Self {
        Self {
            magic: MAGIC,
            versions: vec![PROTOCOL_VERSION],
            app_version: app_version.to_owned(),
        }
    }
}

impl OpenRequest {
    /// Checks every cap (server side, before acting).
    pub fn check(&self) -> Result<(), IpcError> {
        let too_long = |b: &OsBytes| b.0.len() > MAX_ARG_BYTES;
        if self.command.len() > MAX_ARGS
            || self.command.iter().any(too_long)
            || self.working_directory.as_ref().is_some_and(too_long)
            || self.profile.as_ref().is_some_and(|p| p.len() > 256)
            || self
                .activation_token
                .as_ref()
                .is_some_and(|t| t.len() > 4096)
        {
            return Err(IpcError::Protocol("request over a size cap".into()));
        }
        Ok(())
    }
}

/// Where the endpoint lives for this user and desktop session (spec section
/// 10.2): Linux `$XDG_RUNTIME_DIR/<DIR_NAME>/instance-<key>.sock`, where
/// `<key>` is 16 hex digits of a hash of the display name
/// (`WAYLAND_DISPLAY`, else `DISPLAY`); Windows
/// `\\.\pipe\<DIR_NAME>-instance-<user SID>-<session id>`.
///
/// Skeleton: [`IpcError::Unsupported`].
pub fn endpoint() -> Result<PathBuf, IpcError> {
    Err(IpcError::Unsupported)
}

/// The server side: bound early (before the toolkit starts, so a second
/// launch during start-up queues instead of racing), accepted on its own
/// thread after the first frame.
#[derive(Debug)]
pub struct Listener {
    _private: (),
}

impl Listener {
    /// Binds the endpoint, removing a stale socket left by a crashed
    /// instance only after a connect to it was refused.
    ///
    /// Skeleton: [`IpcError::Unsupported`].
    pub fn bind() -> Result<Self, IpcError> {
        Err(IpcError::Unsupported)
    }
}

/// The client side: connects, says hello, sends `request`, returns the
/// response.
///
/// Skeleton: [`IpcError::Unsupported`].
pub fn connect(request: &Request, app_version: &str) -> Result<Response, IpcError> {
    let _ = (request, ClientHello::current(app_version));
    Err(IpcError::Unsupported)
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
}
