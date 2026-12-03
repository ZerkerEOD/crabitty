//! The byte channel under the frames (`WIRE.md` section 1).
//!
//! - **Unix**: one connected `AF_UNIX` stream socket (a `socketpair` end,
//!   fd 3 in the plugin). A descriptor travels as `SCM_RIGHTS` ancillary
//!   data sent with the bytes of the frame flagged `HANDLE`; the receiver
//!   queues descriptors in arrival order and gives one to each `HANDLE`
//!   frame, so where the kernel splits the stream does not matter.
//! - **Windows**: two anonymous pipes, one per direction (a synchronous
//!   duplex handle serialises a blocked read with every write, so one
//!   handle could not carry pings while a read waits). Handles are
//!   duplicated into the plugin by the host and named by value in the
//!   reply; nothing travels beside the bytes.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};

use crate::{Frame, FrameDecoder, ProtocolError, flags};

/// Most descriptors queued without a `HANDLE` frame to claim them.
pub const MAX_QUEUED_HANDLES: usize = 8;

#[cfg(unix)]
pub use std::os::fd::OwnedFd as OsHandle;
#[cfg(windows)]
pub use std::os::windows::io::OwnedHandle as OsHandle;

/// Why the channel failed.
#[derive(Debug)]
pub enum ConnError {
    /// Reading or writing failed.
    Io(io::Error),
    /// The peer broke the protocol.
    Protocol(ProtocolError),
    /// The peer closed the channel.
    Closed,
}

impl fmt::Display for ConnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "channel: {e}"),
            Self::Protocol(e) => write!(f, "{e}"),
            Self::Closed => f.write_str("channel closed"),
        }
    }
}

impl std::error::Error for ConnError {}

impl From<io::Error> for ConnError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ProtocolError> for ConnError {
    fn from(e: ProtocolError) -> Self {
        Self::Protocol(e)
    }
}

/// A frame and the descriptor that came with it.
#[derive(Debug)]
pub struct Received {
    /// The frame.
    pub frame: Frame,
    /// The descriptor of a `HANDLE` frame (Unix only; on Windows the
    /// handle value is in the payload).
    pub handle: Option<OsHandle>,
}

enum ReadSide {
    #[cfg(unix)]
    Socket(std::os::unix::net::UnixStream),
    Stream(Box<dyn Read + Send>),
}

enum WriteSide {
    #[cfg(unix)]
    Socket(std::os::unix::net::UnixStream),
    Stream(Box<dyn Write + Send>),
}

/// The receiving half.
pub struct ConnReader {
    inner: ReadSide,
    decoder: FrameDecoder,
    handles: VecDeque<OsHandle>,
    buf: Vec<u8>,
}

impl fmt::Debug for ConnReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnReader").finish_non_exhaustive()
    }
}

/// The sending half.
pub struct ConnWriter {
    inner: WriteSide,
}

impl fmt::Debug for ConnWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnWriter").finish_non_exhaustive()
    }
}

/// Both halves of a Unix socket channel.
#[cfg(unix)]
pub fn from_socket(socket: std::os::unix::net::UnixStream) -> io::Result<(ConnReader, ConnWriter)> {
    let w = socket.try_clone()?;
    Ok((
        ConnReader::new(ReadSide::Socket(socket)),
        ConnWriter {
            inner: WriteSide::Socket(w),
        },
    ))
}

/// A channel over two byte streams (Windows pipes; tests).
pub fn from_streams(
    read: impl Read + Send + 'static,
    write: impl Write + Send + 'static,
) -> (ConnReader, ConnWriter) {
    (
        ConnReader::new(ReadSide::Stream(Box::new(read))),
        ConnWriter {
            inner: WriteSide::Stream(Box::new(write)),
        },
    )
}

impl ConnReader {
    fn new(inner: ReadSide) -> Self {
        Self {
            inner,
            decoder: FrameDecoder::new(),
            handles: VecDeque::new(),
            buf: vec![0; 64 * 1024],
        }
    }

    /// Bounds how long [`Self::recv`] waits for bytes (socket channels;
    /// ignored for streams).
    pub fn set_read_timeout(&self, t: Option<std::time::Duration>) -> io::Result<()> {
        match &self.inner {
            #[cfg(unix)]
            ReadSide::Socket(s) => s.set_read_timeout(t),
            ReadSide::Stream(_) => {
                let _ = t;
                Ok(())
            }
        }
    }

    /// The next frame. [`ConnError::Closed`] at end of stream (an end in
    /// the middle of a frame is a protocol error).
    pub fn recv(&mut self) -> Result<Received, ConnError> {
        loop {
            if let Some(frame) = self.decoder.next_frame()? {
                let handle = if frame.flags & flags::HANDLE != 0 {
                    self.take_handle()?
                } else {
                    None
                };
                return Ok(Received { frame, handle });
            }
            let n = self.fill()?;
            if n == 0 {
                return Err(if self.decoder.is_empty() {
                    ConnError::Closed
                } else {
                    ConnError::Protocol(ProtocolError::BadControl("channel ended inside a frame"))
                });
            }
        }
    }

    #[cfg(unix)]
    fn take_handle(&mut self) -> Result<Option<OsHandle>, ConnError> {
        match self.handles.pop_front() {
            Some(h) => Ok(Some(h)),
            None => match self.inner {
                ReadSide::Socket(_) => Err(ConnError::Protocol(ProtocolError::BadControl(
                    "HANDLE frame without a descriptor",
                ))),
                ReadSide::Stream(_) => Ok(None),
            },
        }
    }

    #[cfg(not(unix))]
    fn take_handle(&mut self) -> Result<Option<OsHandle>, ConnError> {
        Ok(self.handles.pop_front())
    }

    fn fill(&mut self) -> Result<usize, ConnError> {
        let n = match &mut self.inner {
            #[cfg(unix)]
            ReadSide::Socket(s) => {
                let (n, fds) = unix::recv(s, &mut self.buf)?;
                for fd in fds {
                    if self.handles.len() >= MAX_QUEUED_HANDLES {
                        return Err(ConnError::Protocol(ProtocolError::BadControl(
                            "too many unclaimed descriptors",
                        )));
                    }
                    self.handles.push_back(fd);
                }
                n
            }
            ReadSide::Stream(r) => loop {
                match r.read(&mut self.buf) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => break other?,
                }
            },
        };
        self.decoder.push(&self.buf[..n]);
        Ok(n)
    }
}

impl ConnWriter {
    /// Sends one frame.
    pub fn send(&mut self, frame: &Frame) -> Result<(), ConnError> {
        let mut out = Vec::with_capacity(crate::HEADER_LEN + frame.payload.len());
        frame.encode_into(&mut out)?;
        match &mut self.inner {
            #[cfg(unix)]
            WriteSide::Socket(s) => s.write_all(&out)?,
            WriteSide::Stream(w) => {
                w.write_all(&out)?;
                w.flush()?;
            }
        }
        Ok(())
    }

    /// Sends one frame with a descriptor attached (the frame must carry
    /// `HANDLE`). Unix sockets only.
    #[cfg(unix)]
    pub fn send_with_fd(
        &mut self,
        frame: &Frame,
        fd: std::os::fd::BorrowedFd<'_>,
    ) -> Result<(), ConnError> {
        if frame.flags & flags::HANDLE == 0 {
            return Err(ConnError::Protocol(ProtocolError::BadFlags(frame.flags)));
        }
        let mut out = Vec::with_capacity(crate::HEADER_LEN + frame.payload.len());
        frame.encode_into(&mut out)?;
        match &mut self.inner {
            WriteSide::Socket(s) => {
                let sent = unix::send(s, &out, fd)?;
                s.write_all(&out[sent..])?;
                Ok(())
            }
            WriteSide::Stream(_) => Err(ConnError::Io(io::Error::new(
                io::ErrorKind::Unsupported,
                "descriptors need a socket channel",
            ))),
        }
    }

    /// Writes bytes as they are, framed or not (protocol tests).
    pub fn send_raw(&mut self, bytes: &[u8]) -> Result<(), ConnError> {
        match &mut self.inner {
            #[cfg(unix)]
            WriteSide::Socket(s) => s.write_all(bytes)?,
            WriteSide::Stream(w) => {
                w.write_all(bytes)?;
                w.flush()?;
            }
        }
        Ok(())
    }

    /// Shuts the sending direction (the peer reads end of stream).
    pub fn close(&mut self) {
        match &mut self.inner {
            #[cfg(unix)]
            WriteSide::Socket(s) => {
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
            WriteSide::Stream(w) => {
                let _ = w.flush();
                // Replacing the writer drops (closes) it.
                self.inner = WriteSide::Stream(Box::new(io::sink()));
            }
        }
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
mod unix {
    use std::io::{self, IoSlice, IoSliceMut};
    use std::mem::MaybeUninit;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    use rustix::net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags,
    };

    /// Sends the first bytes of `bytes` with `fd`; returns how many went.
    pub(super) fn send(s: &UnixStream, bytes: &[u8], fd: BorrowedFd<'_>) -> io::Result<usize> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut cmsg = SendAncillaryBuffer::new(&mut space);
        let fds = [fd];
        if !cmsg.push(SendAncillaryMessage::ScmRights(&fds)) {
            return Err(io::Error::other("ancillary buffer too small"));
        }
        loop {
            match rustix::net::sendmsg(s, &[IoSlice::new(bytes)], &mut cmsg, SendFlags::NOSIGNAL) {
                Ok(n) => return Ok(n),
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Receives bytes and any descriptors (close-on-exec).
    pub(super) fn recv(s: &UnixStream, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut cmsg = RecvAncillaryBuffer::new(&mut space);
        let msg = loop {
            match rustix::net::recvmsg(
                s,
                &mut [IoSliceMut::new(buf)],
                &mut cmsg,
                RecvFlags::CMSG_CLOEXEC,
            ) {
                Ok(m) => break m,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let mut fds = Vec::new();
        for m in cmsg.drain() {
            if let RecvAncillaryMessage::ScmRights(it) = m {
                fds.extend(it);
            }
        }
        if msg.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "descriptors were truncated",
            ));
        }
        Ok((msg.bytes, fds))
    }
}

/// Apple targets have neither `MSG_NOSIGNAL` nor `MSG_CMSG_CLOEXEC`, and no
/// plugin runs as a separate program there yet: a socket connection reports
/// "unsupported" rather than pass descriptors without those guarantees.
#[cfg(target_vendor = "apple")]
mod unix {
    use std::io;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "no descriptor passing on this platform",
        )
    }

    pub(super) fn send(s: &UnixStream, bytes: &[u8], fd: BorrowedFd<'_>) -> io::Result<usize> {
        let _ = (s, bytes, fd);
        Err(unsupported())
    }

    pub(super) fn recv(s: &UnixStream, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        let _ = (s, buf);
        Err(unsupported())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[test]
    fn descriptors_follow_their_frames() {
        use std::io::Seek;
        use std::os::fd::AsFd;
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (_ra, mut wa) = from_socket(a).unwrap();
        let (mut rb, _wb) = from_socket(b).unwrap();
        let mut f = tempfile_in_target();
        f.write_all(b"secret").unwrap();
        f.rewind().unwrap();
        let plain = Frame {
            channel: 1,
            flags: flags::OPEN,
            payload: vec![1; 100_000],
        };
        let with = Frame {
            channel: 1,
            flags: flags::END | flags::HANDLE,
            payload: vec![2; 10],
        };
        wa.send(&plain).unwrap();
        wa.send_with_fd(&with, f.as_fd()).unwrap();
        let r1 = rb.recv().unwrap();
        assert_eq!(r1.frame, plain);
        assert!(r1.handle.is_none());
        let r2 = rb.recv().unwrap();
        assert_eq!(r2.frame, with);
        let mut got = String::new();
        std::fs::File::from(r2.handle.unwrap())
            .read_to_string(&mut got)
            .unwrap();
        assert_eq!(got, "secret");
        drop(wa);
        drop(_ra);
        assert!(matches!(rb.recv(), Err(ConnError::Closed)));
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    fn tempfile_in_target() -> std::fs::File {
        let dir = std::env::temp_dir().join(format!("rpc-conn-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&p)
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        f
    }

    #[test]
    fn streams_carry_frames() {
        let mut wire = Vec::new();
        let f = Frame {
            channel: 0,
            flags: 0,
            payload: b"abc".to_vec(),
        };
        f.encode_into(&mut wire).unwrap();
        let (mut r, _w) = from_streams(io::Cursor::new(wire), io::sink());
        assert_eq!(r.recv().unwrap().frame, f);
        assert!(matches!(r.recv(), Err(ConnError::Closed)));
        let (mut r, _w) = from_streams(io::Cursor::new(vec![1, 0, 0, 0]), io::sink());
        assert!(matches!(r.recv(), Err(ConnError::Protocol(_))));
    }
}
