//! The hand-over channel's messages (spec 4.4): frames on the private
//! socketpair between the running daemon ("old") and the one taking over
//! ("new"). Normative for this build only: both ends are the same product,
//! and the hello names the version, so the format may change between
//! releases as long as [`VERSION`] does.
//!
//! Frame: `len: u32` LE (1 to [`MAX_FRAME`]), then `len` bytes of body. The
//! body is one [`Msg`] in postcard; nothing may follow it. Descriptors
//! travel as `SCM_RIGHTS` on a frame's first bytes: a `Pane` frame with a
//! live program carries exactly two (the PTY master, then the pidfd), a
//! `PaneAt` frame with a live program exactly one (the PTY master; the
//! program is named by its start time in the frame), a `Commit` frame
//! exactly one (the endpoint's start lock), every other frame none (a
//! `PaneHosted` frame carries a claim on the pane's host instead);
//! anything else refuses the frame. On Windows nothing travels beside a
//! frame (the channel is a named pipe; `Commit` carries nothing there) and
//! panes move as `PaneHosted`. New kinds are appended at the end of
//! [`Msg`], so the earlier kinds keep their numbers. Every buffer holding a frame is
//! wiped when dropped ([`Frame`]); [`PaneMsg`] wipes the pane's pending
//! input and job token on drop (spec 4.4: secrets in the hand-over are
//! wiped).
//!
//! Order:
//! ```text
//! new → old  Hello
//! old → new  Manifest, Pane × manifest.panes, End
//! new → old  Ready | Failed
//! old → new  Commit (+ start lock)            -- old stopped listening
//! new → old  Bound | Failed                   -- new holds the endpoint
//! old → new  Released                         -- old's services stopped
//! ```
//! A `Failed` (or a closed channel, or a deadline) before `Bound` leaves the
//! old daemon serving.

use std::io;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// A descriptor sent beside a frame (Unix).
#[cfg(unix)]
pub type SendFd<'a> = BorrowedFd<'a>;
/// A descriptor received beside a frame (Unix).
#[cfg(unix)]
pub type RecvFd = OwnedFd;
/// Nothing travels beside a frame on Windows: no value of this type exists.
#[cfg(windows)]
#[derive(Debug)]
pub enum NoFd {}
/// What is sent beside a frame: nothing on Windows.
#[cfg(windows)]
pub type SendFd<'a> = &'a NoFd;
/// What is received beside a frame: nothing on Windows.
#[cfg(windows)]
pub type RecvFd = NoFd;

use crabitty_crypto::zeroize::{Zeroize, Zeroizing};
pub use crabitty_pty::hostwire::HostClaim;
use serde::{Deserialize, Serialize};

pub mod adopt;

/// First bytes of a hello.
pub const MAGIC: [u8; 8] = *b"CRBTUPG\0";
/// This build's hand-over version.
pub const VERSION: u32 = 1;
/// The largest frame (a pane's full saved state with inline images).
pub const MAX_FRAME: usize = 512 << 20;
/// The largest frame of every kind but `Pane` and `Manifest`.
pub const MAX_SMALL_FRAME: usize = 64 << 10;
/// The largest `Manifest` frame (up to 1024 sessions' layout files).
pub const MAX_MANIFEST_FRAME: usize = 64 << 20;
/// Panes in one hand-over (the daemon's hard maximum, 4.5).
pub const MAX_PANES: u32 = 4096;
/// The highest pane instance a manifest may name (the new daemon counts up
/// to it).
pub const MAX_INSTANCE: u32 = 1 << 26;
/// Sessions in one hand-over (the hard maximum, 4.5).
pub const MAX_SESSIONS: usize = 1024;
/// A pane's input not yet written to its program.
pub const MAX_PENDING_INPUT: usize = 16 << 20;
/// Text fields (messages, names, profile names).
pub const MAX_TEXT: usize = 4096;

/// The new daemon introduces itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// [`MAGIC`].
    pub magic: [u8; 8],
    /// [`VERSION`].
    pub version: u32,
    /// Its process id (the old daemon checks it is the child it started).
    pub pid: u32,
    /// Its package version (logged).
    pub app_version: String,
    /// Its engine's conformance revision.
    pub conformance_rev: u32,
    /// The newest saved-state version it reads.
    pub saved_state_version: u32,
}

/// One session (not an adopted tmux one).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMsg {
    /// The layout file's bytes (`persist::SavedSession::encode`), decoded
    /// and validated by the same code as a file.
    pub saved: Vec<u8>,
}

/// What the old daemon hands over besides the panes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The daemon epoch the new daemon keeps (clients resume, 6.10).
    pub epoch: u64,
    /// The old engine's conformance revision.
    pub conformance_rev: u32,
    /// Sessions with their layouts.
    pub sessions: Vec<SessionMsg>,
    /// Adopted tmux sessions, re-adopted by name (spec 11.1).
    pub tmux: Vec<String>,
    /// How many `Pane` frames follow.
    pub panes: u32,
    /// The highest pane instance the old daemon gave out: the new one
    /// gives out higher ones only, so a client never takes a taken-over
    /// pane for the one its mirror holds (6.10: a new instance means a
    /// snapshot; the record stream starts over in the new daemon).
    pub max_instance: u32,
}

/// How a pane was started (`core::PaneLaunch`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchMsg {
    /// Profile.
    pub profile: Option<String>,
    /// Shell integration injected.
    pub integrated: bool,
    /// Why integration could not be prepared.
    pub integration_error: Option<String>,
    /// A start-up warning.
    pub warning: Option<String>,
    /// Program file name.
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
    /// The program runs and this frame carries its master and pidfd.
    pub live: bool,
    /// The program exited: `(code, signal)` as far as known.
    pub exited: Option<(Option<i32>, Option<i32>)>,
    /// Input queued for the program and not yet written (wiped on drop).
    pub pending_input: Vec<u8>,
    /// The engine's saved state: a snapshot container (`session-proto`)
    /// with the full history and inline images.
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

/// One frame's message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Msg {
    /// new → old.
    Hello(Hello),
    /// old → new.
    Manifest(Manifest),
    /// old → new (+ master and pidfd when `live`).
    Pane(PaneMsg),
    /// old → new: every pane was sent.
    End,
    /// new → old: everything restored.
    Ready,
    /// old → new: the old daemon stopped listening (+ the start lock).
    Commit,
    /// new → old: the new daemon holds the endpoint.
    Bound,
    /// old → new: the old daemon's services stopped.
    Released,
    /// Either way: the hand-over stops (at most [`MAX_TEXT`] bytes).
    Failed(String),
    /// old → new: one pane whose program is named by its start time in
    /// microseconds (where there are no pidfds), with the master when
    /// `live`. Nothing sends it yet.
    PaneAt(PaneMsg, u64),
    /// old → new: one pane kept by a pane host (Windows), with a claim on
    /// the host instead of descriptors. Nothing sends it yet.
    PaneHosted(PaneMsg, HostClaim),
    /// old → new: the connection a pane sent before makes (its fact,
    /// `core::PaneLaunch::remote`), after that pane's frame and before
    /// `End`. Sent only for such panes, so a hand-over without them is
    /// what it was; a daemon that does not know the kind refuses the
    /// hand-over and the old daemon serves on.
    PaneRemote(PaneRemoteMsg),
}

/// The connection of a pane already sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRemoteMsg {
    /// Session.
    pub session: u64,
    /// Pane.
    pub pane: u64,
    /// The facts, as a window gives them to the daemon (checked again by
    /// the receiver).
    pub remote: crabitty_session_proto::remote::RemoteSpawn,
    /// A command mark had come on the connection (its marks mode is
    /// `injected`); `false` when the sender does not know.
    pub marked: bool,
}

impl Msg {
    /// The descriptors this message must carry.
    #[must_use]
    pub fn fds(&self) -> usize {
        match self {
            Self::Pane(p) if p.live => 2,
            Self::PaneAt(p, _) if p.live => 1,
            // The start lock (Unix; Windows has none to pass).
            Self::Commit => usize::from(cfg!(unix)),
            _ => 0,
        }
    }

    /// The largest frame this kind may use.
    #[must_use]
    pub fn max_frame(&self) -> usize {
        match self {
            Self::Pane(_) | Self::PaneAt(..) | Self::PaneHosted(..) => MAX_FRAME,
            Self::Manifest(_) => MAX_MANIFEST_FRAME,
            _ => MAX_SMALL_FRAME,
        }
    }
}

/// Why a frame was refused.
#[derive(Debug)]
pub enum WireError {
    /// The channel failed or closed.
    Io(io::Error),
    /// The peer broke the format (logged; the hand-over stops).
    Invalid(&'static str),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "hand-over channel: {e}"),
            Self::Invalid(w) => write!(f, "hand-over channel: invalid frame ({w})"),
        }
    }
}

impl From<io::Error> for WireError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// A frame buffer, wiped when dropped.
pub type Frame = Zeroizing<Vec<u8>>;

/// Encodes `m` as one frame (length and body).
pub fn encode(m: &Msg) -> Result<Frame, WireError> {
    let body = Zeroizing::new(postcard::to_allocvec(m).map_err(|_| WireError::Invalid("encode"))?);
    if body.is_empty() || body.len() > m.max_frame() {
        return Err(WireError::Invalid("frame too large"));
    }
    let len = u32::try_from(body.len()).map_err(|_| WireError::Invalid("frame too large"))?;
    let mut f = Zeroizing::new(Vec::with_capacity(body.len() + 4));
    f.extend_from_slice(&len.to_le_bytes());
    f.extend_from_slice(&body);
    Ok(f)
}

/// Decodes and checks one frame body (fuzzed: `fuzz_handover`): postcard
/// without trailing bytes, the kind's size cap, text and count caps, and
/// the descriptor count it must carry (`fds` received with it).
pub fn decode(body: &[u8], fds: usize) -> Result<Msg, WireError> {
    if body.is_empty() || body.len() > MAX_FRAME {
        return Err(WireError::Invalid("frame size"));
    }
    let (m, rest): (Msg, &[u8]) =
        postcard::take_from_bytes(body).map_err(|_| WireError::Invalid("encoding"))?;
    if !rest.is_empty() {
        return Err(WireError::Invalid("trailing bytes"));
    }
    if body.len() > m.max_frame() {
        return Err(WireError::Invalid("frame size for its kind"));
    }
    if fds != m.fds() {
        return Err(WireError::Invalid("descriptor count"));
    }
    validate(&m)?;
    Ok(m)
}

fn text_ok(s: &str) -> bool {
    s.len() <= MAX_TEXT
}

fn validate(m: &Msg) -> Result<(), WireError> {
    let bad = WireError::Invalid;
    match m {
        Msg::Hello(h) => {
            if h.magic != MAGIC {
                return Err(bad("magic"));
            }
            if !text_ok(&h.app_version) {
                return Err(bad("version text"));
            }
        }
        Msg::Manifest(x) => {
            if x.sessions.len() > MAX_SESSIONS || x.tmux.len() > MAX_SESSIONS {
                return Err(bad("too many sessions"));
            }
            if x.max_instance > MAX_INSTANCE {
                return Err(bad("pane instance"));
            }
            if x.panes > MAX_PANES {
                return Err(bad("too many panes"));
            }
            if x.tmux.iter().any(|t| !text_ok(t)) {
                return Err(bad("tmux name"));
            }
        }
        Msg::Pane(p) => validate_pane(p)?,
        Msg::PaneAt(p, started_us) => validate_pane_at(p, *started_us)?,
        Msg::PaneHosted(p, claim) => validate_pane_hosted(p, claim)?,
        Msg::Failed(s) => {
            if !text_ok(s) {
                return Err(bad("message"));
            }
        }
        Msg::PaneRemote(r) => {
            if r.remote.bounds_error().is_some() {
                return Err(bad("pane connection"));
            }
        }
        Msg::End | Msg::Ready | Msg::Commit | Msg::Bound | Msg::Released => {}
    }
    Ok(())
}

/// The checks of a `Pane` frame (both endpoints).
fn validate_pane(p: &PaneMsg) -> Result<(), WireError> {
    let bad = WireError::Invalid;
    let l = &p.launch;
    let texts = [
        l.profile.as_deref(),
        l.integration_error.as_deref(),
        l.warning.as_deref(),
        Some(l.program.as_str()),
        l.jobs_token.as_deref(),
    ];
    if texts.into_iter().flatten().any(|t| !text_ok(t)) {
        return Err(bad("pane text"));
    }
    if p.pending_input.len() > MAX_PENDING_INPUT {
        return Err(bad("pending input"));
    }
    if p.live && (p.pid <= 1 || p.exited.is_some()) {
        return Err(bad("live pane"));
    }
    if p.size[0] == 0 || p.size[1] == 0 {
        return Err(bad("pane size"));
    }
    Ok(())
}

/// The checks of a `PaneAt` frame (both endpoints): a pane's, and a
/// start time for a live program.
fn validate_pane_at(p: &PaneMsg, started_us: u64) -> Result<(), WireError> {
    validate_pane(p)?;
    if p.live && started_us == 0 {
        return Err(WireError::Invalid("start time"));
    }
    Ok(())
}

/// The checks of a `PaneHosted` frame (both endpoints): a pane's, a live
/// program, and a claim on a local pipe for that program.
fn validate_pane_hosted(p: &PaneMsg, claim: &HostClaim) -> Result<(), WireError> {
    validate_pane(p)?;
    if !p.live || !crabitty_pty::hostwire::claim_ok(claim) || claim.child_pid != p.pid {
        return Err(WireError::Invalid("hosted pane"));
    }
    Ok(())
}

/// One end of the hand-over channel.
#[cfg(unix)]
#[derive(Debug)]
pub struct Channel {
    sock: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl Channel {
    /// Over a connected stream socket.
    #[must_use]
    pub fn new(sock: std::os::unix::net::UnixStream) -> Self {
        Self { sock }
    }

    /// The socket.
    #[must_use]
    pub fn socket(&self) -> &std::os::unix::net::UnixStream {
        &self.sock
    }

    /// Another handle on the same channel.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            sock: self.sock.try_clone()?,
        })
    }

    /// Bounds every later receive (`None`: wait for ever).
    pub fn set_deadline(&self, d: Option<std::time::Duration>) -> io::Result<()> {
        let set = self
            .sock
            .set_read_timeout(d)
            .and_then(|()| self.sock.set_write_timeout(d));
        match set {
            // macOS refuses to set a time limit on a socket whose peer has
            // closed ("Invalid argument", 22). Nothing waits on such a
            // socket: the next receive answers the end of the stream and
            // the next send fails, which is what the caller is told then.
            Err(e) if cfg!(target_os = "macos") && e.raw_os_error() == Some(22) => Ok(()),
            other => other,
        }
    }

    /// Sends `m` with `fds` (which must be [`Msg::fds`] many).
    pub fn send(&self, m: &Msg, fds: &[BorrowedFd<'_>]) -> Result<(), WireError> {
        if fds.len() != m.fds() {
            return Err(WireError::Invalid("descriptor count"));
        }
        self.send_frame(&encode(m)?, fds)
    }

    /// Sends one encoded frame (length and body) with `fds`.
    pub(crate) fn send_frame(&self, f: &Frame, fds: &[BorrowedFd<'_>]) -> Result<(), WireError> {
        if fds.is_empty() {
            (&self.sock).write_all(f)?;
        } else {
            crabitty_pty::handover::send_fds(&self.sock, f, fds)?;
        }
        Ok(())
    }

    /// Receives one message and the descriptors that came with it.
    pub fn recv(&self) -> Result<(Msg, Vec<OwnedFd>), WireError> {
        let (body, fds) = self.recv_frame(MAX_FRAME, None)?;
        let m = decode(&body, fds.len())?;
        Ok((m, fds))
    }

    /// Receives one frame body of at most `max` bytes and the descriptors
    /// that came with it. With `until`, the whole frame must be in by then
    /// (the read timeout is set to what is left before every read, so a
    /// peer that sends a byte now and then does not stretch it); without,
    /// the timeout of [`Channel::set_deadline`] bounds each read.
    pub(crate) fn recv_frame(
        &self,
        max: usize,
        until: Option<std::time::Instant>,
    ) -> Result<(Frame, Vec<OwnedFd>), WireError> {
        let mut fds = Vec::new();
        let mut len = [0u8; 4];
        let mut at = 0;
        while at < len.len() {
            at += self.read_some(&mut len[at..], &mut fds, until)?;
        }
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > max {
            return Err(WireError::Invalid("frame size"));
        }
        let mut body: Frame = Zeroizing::new(Vec::new());
        // Grow as bytes arrive: a forged length allocates no more than the
        // peer actually sends.
        let mut chunk = Zeroizing::new(vec![0u8; n.min(256 << 10)]);
        while body.len() < n {
            let want = (n - body.len()).min(chunk.len());
            let got = self.read_some(&mut chunk[..want], &mut fds, until)?;
            body.extend_from_slice(&chunk[..got]);
        }
        Ok((body, fds))
    }

    /// One read of at least one byte, with any descriptors that came.
    fn read_some(
        &self,
        buf: &mut [u8],
        fds: &mut Vec<OwnedFd>,
        until: Option<std::time::Instant>,
    ) -> Result<usize, WireError> {
        if let Some(t) = until {
            let left = t.saturating_duration_since(std::time::Instant::now());
            // Waited for here and not with the socket's read time limit:
            // macOS refuses to set one once the peer has closed, and what
            // the peer wrote before it closed is still to be read.
            if left.is_zero() || !crabitty_pty::stream_readable(self.sock.as_fd(), Some(left))? {
                return Err(WireError::Io(io::ErrorKind::TimedOut.into()));
            }
        }
        let got = crabitty_pty::handover::recv_fds(&self.sock, buf, fds)?;
        if got == 0 {
            return Err(WireError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        if fds.len() > crabitty_pty::handover::MAX_FDS {
            return Err(WireError::Invalid("descriptor count"));
        }
        Ok(got)
    }

    /// Reads to the end (the peer closed) without decoding, so a peer
    /// that is gone is told apart from one that answered.
    pub fn closed(&self) -> bool {
        let mut b = [0u8; 1];
        matches!(crabitty_pty::read_stream(&self.sock, &mut b), Ok(0))
    }
}

#[cfg(unix)]
impl AsFd for Channel {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.sock.as_fd()
    }
}

/// One end of the hand-over channel on Windows: a connection on the
/// upgrade pipe (`crabitty_session_transport::windows_handoff`), whose
/// both ends checked the other's account and integrity level. Clones share
/// the connection.
#[cfg(windows)]
#[derive(Clone, Debug)]
pub struct Channel {
    pipe: std::sync::Arc<crabitty_session_transport::windows_handoff::Handoff>,
}

#[cfg(windows)]
impl Channel {
    /// Over a connection on a hand-over pipe.
    #[must_use]
    pub fn new(pipe: crabitty_session_transport::windows_handoff::Handoff) -> Self {
        Self {
            pipe: std::sync::Arc::new(pipe),
        }
    }

    /// The other end's process id, as the pipe reports it.
    #[must_use]
    pub fn peer_pid(&self) -> Option<u32> {
        self.pipe.peer_pid()
    }

    /// Bounds every later read and write (`None`: wait for ever).
    pub fn set_deadline(&self, d: Option<std::time::Duration>) -> io::Result<()> {
        self.pipe.set_deadline(d);
        Ok(())
    }

    /// Another handle on the same channel.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }

    /// Ends the connection from any thread.
    #[must_use]
    pub fn shutdown_handle(&self) -> crabitty_session_transport::windows_handoff::HandoffShutdown {
        self.pipe.shutdown_handle()
    }

    /// Sends `m` (which must carry nothing beside it on Windows).
    pub fn send(&self, m: &Msg, fds: &[SendFd<'_>]) -> Result<(), WireError> {
        if fds.len() != m.fds() {
            return Err(WireError::Invalid("descriptor count"));
        }
        self.send_frame(&encode(m)?, fds)
    }

    /// Sends one encoded frame (length and body).
    pub(crate) fn send_frame(&self, f: &Frame, fds: &[SendFd<'_>]) -> Result<(), WireError> {
        if !fds.is_empty() {
            return Err(WireError::Invalid("descriptor count"));
        }
        self.pipe.write_all(f)?;
        Ok(())
    }

    /// Receives one message.
    pub fn recv(&self) -> Result<(Msg, Vec<RecvFd>), WireError> {
        let (body, fds) = self.recv_frame(MAX_FRAME, None)?;
        let m = decode(&body, fds.len())?;
        Ok((m, fds))
    }

    /// Receives one frame body of at most `max` bytes; with `until`, the
    /// whole frame must be in by then.
    pub(crate) fn recv_frame(
        &self,
        max: usize,
        until: Option<std::time::Instant>,
    ) -> Result<(Frame, Vec<RecvFd>), WireError> {
        let mut len = [0u8; 4];
        let mut at = 0;
        while at < len.len() {
            at += self.read_some(&mut len[at..], until)?;
        }
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > max {
            return Err(WireError::Invalid("frame size"));
        }
        let mut body: Frame = Zeroizing::new(Vec::new());
        // Grow as bytes arrive, as on Unix.
        let mut chunk = Zeroizing::new(vec![0u8; n.min(256 << 10)]);
        while body.len() < n {
            let want = (n - body.len()).min(chunk.len());
            let got = self.read_some(&mut chunk[..want], until)?;
            body.extend_from_slice(&chunk[..got]);
        }
        Ok((body, Vec::new()))
    }

    fn read_some(
        &self,
        buf: &mut [u8],
        until: Option<std::time::Instant>,
    ) -> Result<usize, WireError> {
        let got = self.pipe.read_some(buf, until)?;
        if got == 0 {
            return Err(WireError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        Ok(got)
    }
}

/// Fuzz body of `handover` (spec 23.4): the frame decoder on arbitrary
/// bytes, with every descriptor count it may see.
pub fn fuzz(data: &[u8]) {
    let Some((&fds, body)) = data.split_first() else {
        return;
    };
    let _ = decode(body, usize::from(fds % 4));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(live: bool) -> PaneMsg {
        PaneMsg {
            session: 1,
            pane: 2,
            size: [80, 24, 0, 0],
            launch: LaunchMsg {
                program: "sh".into(),
                jobs_token: Some("ab".repeat(16)),
                ..LaunchMsg::default()
            },
            pid: if live { 4242 } else { 0 },
            live,
            exited: (!live).then_some((Some(0), None)),
            pending_input: b"typed".to_vec(),
            snapshot: vec![1, 2, 3],
        }
    }

    fn body(f: &Frame) -> &[u8] {
        &f[4..]
    }

    fn every_kind() -> Vec<Msg> {
        vec![
            Msg::Hello(Hello {
                magic: MAGIC,
                version: VERSION,
                pid: 7,
                app_version: "0.0.0".into(),
                conformance_rev: 9,
                saved_state_version: 6,
            }),
            Msg::Manifest(Manifest {
                epoch: 3,
                conformance_rev: 9,
                sessions: vec![SessionMsg { saved: vec![9; 10] }],
                tmux: vec!["work".into()],
                panes: 2,
                max_instance: 5,
            }),
            Msg::Pane(pane(true)),
            Msg::Pane(pane(false)),
            Msg::End,
            Msg::Ready,
            Msg::Commit,
            Msg::Bound,
            Msg::Released,
            Msg::Failed("no".into()),
            Msg::PaneRemote(remote()),
        ]
    }

    fn remote() -> PaneRemoteMsg {
        PaneRemoteMsg {
            session: 1,
            pane: 2,
            remote: crabitty_session_proto::remote::RemoteSpawn {
                alias: "web".into(),
                wsl_distro: None,
                marks: crabitty_session_proto::remote::SshMarks::Posix,
                target: Some("me@web:22".into()),
                jump: None,
                group: Some("Clients".into()),
                source: "dev.example.ssh".into(),
            },
            marked: true,
        }
    }

    /// Broken, this shows a pane's connection that is over its bounds
    /// taken by the new daemon (it would build a command line from it),
    /// one that carries descriptors accepted, or the kind given another
    /// number than the one after the hosted pane (an older new daemon
    /// would then read it as another kind).
    #[test]
    fn a_panes_connection_is_checked() {
        let f = encode(&Msg::PaneRemote(remote())).unwrap();
        assert_eq!(body(&f)[0], 11, "the kind after `PaneHosted`");
        assert_eq!(decode(body(&f), 0).unwrap(), Msg::PaneRemote(remote()));
        assert!(decode(body(&f), 1).is_err());
        let mut long = remote();
        long.remote.alias = "a".repeat(256);
        let f = encode(&Msg::PaneRemote(long)).unwrap();
        assert!(decode(body(&f), 0).is_err());
        let mut nul = remote();
        nul.remote.group = Some("a\0b".into());
        let f = encode(&Msg::PaneRemote(nul)).unwrap();
        assert!(decode(body(&f), 0).is_err());
    }

    /// The committed fuzz seeds (`fuzz/seeds/handover`: the descriptor
    /// count, then a frame body; made from [`every_kind`]) are one valid
    /// frame of every kind. Unix: the seed of `Commit` carries the start
    /// lock, which Windows does not pass.
    #[cfg(unix)]
    #[test]
    fn the_fuzz_seeds_are_valid_frames_of_every_kind() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/handover");
        let mut kinds = std::collections::BTreeSet::new();
        for e in std::fs::read_dir(&dir).unwrap() {
            let seed = std::fs::read(e.unwrap().path()).unwrap();
            let m = decode(&seed[1..], usize::from(seed[0] % 4)).unwrap();
            kinds.insert(format!("{:?}", std::mem::discriminant(&m)));
        }
        // Every kind, the two appended pane kinds included (`10`, `11`),
        // and a pane's connection (`12`).
        assert_eq!(kinds.len(), 12, "every kind");
    }

    #[test]
    fn every_kind_round_trips() {
        let all = every_kind();
        for m in all {
            let f = encode(&m).unwrap();
            assert_eq!(decode(body(&f), m.fds()).unwrap(), m);
        }
    }

    #[test]
    fn hostile_frames_are_refused() {
        // Wrong descriptor counts.
        let f = encode(&Msg::Pane(pane(true))).unwrap();
        assert!(decode(body(&f), 0).is_err());
        assert!(decode(body(&f), 3).is_err());
        let f = encode(&Msg::Ready).unwrap();
        assert!(decode(body(&f), 1).is_err());
        // Trailing bytes, truncation, bad magic.
        let mut b = body(&f).to_vec();
        b.push(0);
        assert!(decode(&b, 0).is_err());
        let f = encode(&Msg::Pane(pane(false))).unwrap();
        for n in 0..body(&f).len() {
            assert!(decode(&body(&f)[..n], 0).is_err(), "prefix {n}");
        }
        let mut h = Hello {
            magic: MAGIC,
            version: VERSION,
            pid: 1,
            app_version: String::new(),
            conformance_rev: 9,
            saved_state_version: 6,
        };
        h.magic[0] ^= 1;
        let f = encode(&Msg::Hello(h)).unwrap();
        assert!(decode(body(&f), 0).is_err());
        // A live pane that claims an exit, or pid 1.
        let mut p = pane(true);
        p.pid = 1;
        let f = encode(&Msg::Pane(p)).unwrap();
        assert!(decode(body(&f), 2).is_err());
        // Oversized text.
        let f = encode(&Msg::Failed("x".repeat(MAX_TEXT + 1))).unwrap();
        assert!(decode(body(&f), 0).is_err());
        // A small kind padded past its cap.
        let big = Msg::Manifest(Manifest {
            epoch: 0,
            conformance_rev: 0,
            sessions: (0..MAX_SESSIONS + 1)
                .map(|_| SessionMsg { saved: Vec::new() })
                .collect(),
            tmux: Vec::new(),
            panes: 0,
            max_instance: 0,
        });
        let f = encode(&big).unwrap();
        assert!(decode(body(&f), 0).is_err());
    }

    // Descriptors travel with frames on Linux and macOS.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn frames_travel_with_their_descriptors() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (a, b) = (Channel::new(a), Channel::new(b));
        let f1 = std::fs::File::open("/dev/null").unwrap();
        let f2 = std::fs::File::open("/dev/null").unwrap();
        a.send(&Msg::Pane(pane(true)), &[f1.as_fd(), f2.as_fd()])
            .unwrap();
        a.send(&Msg::End, &[]).unwrap();
        let (m, fds) = b.recv().unwrap();
        assert_eq!(m, Msg::Pane(pane(true)));
        assert_eq!(fds.len(), 2);
        let (m, fds) = b.recv().unwrap();
        assert_eq!((m, fds.len()), (Msg::End, 0));
        // Sending with the wrong count is refused before anything is sent.
        assert!(a.send(&Msg::End, &[f1.as_fd()]).is_err());
        drop(a);
        assert!(b.recv().is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_forged_length_allocates_nothing_it_was_not_sent() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let b = Channel::new(b);
        (&a).write_all(&(MAX_FRAME as u32).to_le_bytes()).unwrap();
        (&a).write_all(&[0; 10]).unwrap();
        drop(a);
        assert!(b.recv().is_err());
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let b = Channel::new(b);
        (&a).write_all(&u32::MAX.to_le_bytes()).unwrap();
        assert!(matches!(b.recv(), Err(WireError::Invalid(_))));
    }

    fn claim(child_pid: u32) -> HostClaim {
        HostClaim {
            host_pid: 77,
            pipe: crabitty_pty::hostwire::control_pipe_name("d", "S-1-5-21-1-2-3-1001", "0a1b"),
            token: crabitty_pty::hostwire::Token([5; crabitty_pty::hostwire::TOKEN_LEN]),
            child_pid,
        }
    }

    /// Broken, this shows a kind appended for macOS (a start time in the
    /// frame) or Windows (a claim on the pane's host) that does not come
    /// back as sent, or that asks for the wrong number of descriptors.
    #[test]
    fn the_appended_pane_kinds_round_trip_with_their_descriptor_counts() {
        let kinds = [
            (Msg::PaneAt(pane(true), 1_733_000_000_000_000), 1),
            (Msg::PaneAt(pane(false), 0), 0),
            (Msg::PaneHosted(pane(true), claim(4242)), 0),
        ];
        for (m, fds) in kinds {
            assert_eq!(m.fds(), fds, "{m:?}");
            let f = encode(&m).unwrap();
            assert_eq!(decode(body(&f), fds).unwrap(), m);
            for wrong in [0, 1, 2, 3].into_iter().filter(|&n| n != fds) {
                assert!(decode(body(&f), wrong).is_err(), "{m:?} with {wrong}");
            }
        }
    }

    /// Broken, this shows a live program without a start time, a hosted
    /// pane whose claim names another program or a pipe that is not
    /// local, or a hosted pane without a program, being accepted.
    #[test]
    fn the_appended_pane_kinds_are_checked() {
        let f = encode(&Msg::PaneAt(pane(true), 0)).unwrap();
        assert!(decode(body(&f), 1).is_err());
        let f = encode(&Msg::PaneHosted(pane(true), claim(4243))).unwrap();
        assert!(decode(body(&f), 0).is_err());
        let mut far = claim(4242);
        far.pipe = r"\\server\pipe\x".into();
        let f = encode(&Msg::PaneHosted(pane(true), far)).unwrap();
        assert!(decode(body(&f), 0).is_err());
        let f = encode(&Msg::PaneHosted(pane(false), claim(0))).unwrap();
        assert!(decode(body(&f), 0).is_err());
    }

    /// The body of a live `Pane` frame as this format wrote it before any
    /// kind was appended (the committed seed `fuzz/seeds/handover/02`
    /// without its descriptor count): `pane(true)`.
    const RECORDED_PANE: &[u8] = &[
        0x02, 0x01, 0x02, 0x50, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x73, 0x68, 0x01,
        0x20, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62,
        0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61, 0x62, 0x61,
        0x62, 0x61, 0x62, 0x92, 0x21, 0x01, 0x00, 0x05, 0x74, 0x79, 0x70, 0x65, 0x64, 0x03, 0x01,
        0x02, 0x03,
    ];

    /// Broken, this shows an older daemon's `Pane` frame no longer read
    /// the same (a kind inserted before it, or its fields changed), which
    /// would break a live upgrade between two Linux versions.
    #[test]
    fn a_recorded_pane_frame_still_decodes() {
        assert_eq!(decode(RECORDED_PANE, 2).unwrap(), Msg::Pane(pane(true)));
        assert_eq!(
            body(&encode(&Msg::Pane(pane(true))).unwrap()),
            RECORDED_PANE
        );
    }

    #[test]
    fn fuzz_body_runs_on_garbage() {
        for i in 0..512u32 {
            let data: Vec<u8> = (0..(i % 97)).map(|j| (i * 31 + j * 7) as u8).collect();
            fuzz(&data);
        }
    }
}
