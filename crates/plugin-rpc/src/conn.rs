//! The byte channel under the frames (`WIRE.md` section 1).
//!
//! - **Unix**: one connected `AF_UNIX` stream socket (a `socketpair` end,
//!   fd 3 in the plugin). A descriptor travels as `SCM_RIGHTS` ancillary
//!   data sent with the bytes of the frame flagged `HANDLE`; the receiver
//!   queues descriptors in arrival order and gives one to each `HANDLE`
//!   frame, so where the kernel splits the stream does not matter.
//!   Linux sends with `MSG_NOSIGNAL` and receives with `MSG_CMSG_CLOEXEC`.
//!   Apple systems have neither flag: the socket is marked `SO_NOSIGPIPE`
//!   when the channel is made (a write to a closed peer fails with `EPIPE`
//!   instead of raising `SIGPIPE`), and a received descriptor is marked
//!   close-on-exec right after `recvmsg`. Between the two a program
//!   another thread of the receiver starts could inherit it. The host never
//!   accepts descriptors at all ([`ConnReader::refuse_descriptors`]): on
//!   Linux the kernel discards them unseen; macOS installs a passed
//!   descriptor even when the reader offers no room for it (and does not
//!   report the cut), so there they are received and closed at once, with
//!   the same instant of exposure. The plugin that receives descriptors
//!   cannot start a program in its box.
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

/// Bytes of ancillary room a refusing reader offers on Apple systems: one
/// `SCM_RIGHTS` message of 65 536 descriptors and its header. The test
/// `a_refusing_reader_closes_every_descriptor_of_the_largest_message`
/// fails if the system lets a sender build a larger message.
#[cfg(target_vendor = "apple")]
const REFUSE_ROOM: usize = rustix::cmsg_space!(ScmRights(MOST_PASSED));

/// The most descriptors [`REFUSE_ROOM`] holds in one message.
#[cfg(any(target_vendor = "apple", all(test, unix)))]
const MOST_PASSED: usize = 65_536;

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
    refuse: bool,
    /// Apple systems: room for every descriptor one message can carry,
    /// allocated when descriptors are refused. Read on Unix only (a
    /// Windows channel is two pipes and passes no descriptors).
    #[cfg_attr(not(unix), allow(dead_code))]
    refuse_room: Vec<std::mem::MaybeUninit<u8>>,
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
    // No `MSG_NOSIGNAL` on Apple systems: the socket itself is told not to
    // raise `SIGPIPE` (the clone below shares the same open socket).
    #[cfg(target_vendor = "apple")]
    rustix::net::sockopt::set_socket_nosigpipe(&socket, true)?;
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
            refuse: false,
            refuse_room: Vec::new(),
        }
    }

    /// From now on no descriptor is accepted: a read that brings one fails
    /// and the descriptor is not kept. On Linux the reads offer the kernel
    /// no room for ancillary data, so it discards a passed descriptor
    /// before it becomes one of this process's; on macOS, which installs
    /// it anyway, it is received and closed at once. The host calls this on
    /// every plugin's channel (plugins never pass descriptors to the host).
    pub fn refuse_descriptors(&mut self) {
        self.refuse = true;
        #[cfg(target_vendor = "apple")]
        {
            self.refuse_room = vec![std::mem::MaybeUninit::uninit(); REFUSE_ROOM];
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
                if self.refuse {
                    let n = unix::recv_refusing(s, &mut self.buf, &mut self.refuse_room)?;
                    self.decoder.push(&self.buf[..n]);
                    return Ok(n);
                }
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

#[cfg(unix)]
mod unix {
    use std::io::{self, IoSlice, IoSliceMut};
    use std::mem::MaybeUninit;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    use rustix::net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags,
    };

    /// Linux: no `SIGPIPE` for this send. Apple systems: the socket was
    /// marked `SO_NOSIGPIPE` by `from_socket`.
    #[cfg(not(target_vendor = "apple"))]
    const SEND: SendFlags = SendFlags::NOSIGNAL;
    #[cfg(target_vendor = "apple")]
    const SEND: SendFlags = SendFlags::empty();

    /// Linux: received descriptors are close-on-exec atomically. Apple
    /// systems: marked by [`recv`] right after the call.
    #[cfg(not(target_vendor = "apple"))]
    const RECV: RecvFlags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(target_vendor = "apple")]
    const RECV: RecvFlags = RecvFlags::empty();

    /// Sends the first bytes of `bytes` with `fd`; returns how many went.
    pub(super) fn send(s: &UnixStream, bytes: &[u8], fd: BorrowedFd<'_>) -> io::Result<usize> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut cmsg = SendAncillaryBuffer::new(&mut space);
        let fds = [fd];
        if !cmsg.push(SendAncillaryMessage::ScmRights(&fds)) {
            return Err(io::Error::other("ancillary buffer too small"));
        }
        loop {
            match rustix::net::sendmsg(s, &[IoSlice::new(bytes)], &mut cmsg, SEND) {
                Ok(n) => return Ok(n),
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Before a blocking receive on macOS: waits in `poll(2)` until there
    /// is something to read, within the socket's own read time limit (a
    /// limit that ran out is the error a receive gives then). A thread
    /// asleep in `recvmsg(2)` there is now and then not woken when the
    /// other side writes and then shuts its sending direction
    /// ([`super::ConnWriter::close`]) while it keeps the socket; the end
    /// is there by then, and a later receive reads it at once. Measured
    /// with a probe on a Mac (macOS 27.2.1): a plain blocking read missed
    /// the end about once in 2 000 tries, a reader that waits in `poll`
    /// first never in 1.1 million. Nothing on other systems.
    fn await_readable(s: &UnixStream) -> io::Result<()> {
        #[cfg(target_vendor = "apple")]
        {
            use rustix::event::{PollFd, PollFlags, Timespec};
            use std::time::Instant;
            let end = s
                .read_timeout()?
                .and_then(|d| Instant::now().checked_add(d));
            loop {
                let left = end.map(|e| {
                    let d = e.saturating_duration_since(Instant::now());
                    Timespec {
                        tv_sec: d.as_secs().try_into().unwrap_or(i64::MAX),
                        tv_nsec: d.subsec_nanos().into(),
                    }
                });
                let mut p = [PollFd::new(s, PollFlags::IN)];
                match rustix::event::poll(&mut p, left.as_ref()) {
                    Ok(0) => return Err(rustix::io::Errno::AGAIN.into()),
                    Ok(_) => return Ok(()),
                    Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = s;
            Ok(())
        }
    }

    /// Receives bytes and any descriptors (close-on-exec).
    pub(super) fn recv(s: &UnixStream, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        await_readable(s)?;
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut cmsg = RecvAncillaryBuffer::new(&mut space);
        let msg = loop {
            match rustix::net::recvmsg(s, &mut [IoSliceMut::new(buf)], &mut cmsg, RECV) {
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
        #[cfg(target_vendor = "apple")]
        for fd in &fds {
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
        }
        if msg.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "descriptors were truncated",
            ));
        }
        Ok((msg.bytes, fds))
    }

    /// Receives bytes with no room for ancillary data: the kernel discards
    /// any descriptor that came with them (it is never installed in this
    /// process) and reports the cut, which is an error here.
    #[cfg(not(target_vendor = "apple"))]
    pub(super) fn recv_refusing(
        s: &UnixStream,
        buf: &mut [u8],
        _room: &mut [MaybeUninit<u8>],
    ) -> io::Result<usize> {
        // Empty: a zero length (Linux discards what does not fit).
        let mut none: [MaybeUninit<u8>; 0] = [];
        let mut cmsg = RecvAncillaryBuffer::new(&mut none);
        let msg = loop {
            match rustix::net::recvmsg(s, &mut [IoSliceMut::new(buf)], &mut cmsg, RECV) {
                Ok(m) => break m,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        };
        if msg.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
            return Err(refused());
        }
        Ok(msg.bytes)
    }

    /// macOS installs every passed descriptor in the receiver, also those
    /// that do not fit the room it gave, and loses their numbers (measured
    /// on macOS 15.8 in the project's macOS workflow). So the room here is
    /// [`super::REFUSE_ROOM`], more than the largest message the system
    /// lets a sender build (measured by the test
    /// `a_refusing_reader_closes_every_descriptor_of_the_largest_message`),
    /// and every descriptor that came is closed at once. A message the
    /// room did not hold whole is an error as well.
    #[cfg(target_vendor = "apple")]
    pub(super) fn recv_refusing(
        s: &UnixStream,
        buf: &mut [u8],
        room: &mut [MaybeUninit<u8>],
    ) -> io::Result<usize> {
        await_readable(s)?;
        let mut cmsg = RecvAncillaryBuffer::new(room);
        let msg = loop {
            match rustix::net::recvmsg(s, &mut [IoSliceMut::new(buf)], &mut cmsg, RECV) {
                Ok(m) => break m,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let mut any = false;
        for m in cmsg.drain() {
            if let RecvAncillaryMessage::ScmRights(it) = m {
                // Each `OwnedFd` closes as it is dropped.
                any |= it.count() > 0;
            }
        }
        if any || msg.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
            return Err(refused());
        }
        Ok(msg.bytes)
    }

    fn refused() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the peer passed a descriptor on a channel that takes none",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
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
        // From a thread: the first frame is larger than a socket's buffer
        // on macOS (a few KiB), so the sender waits for the reader.
        let sender = {
            let plain = plain.clone();
            let with = with.clone();
            std::thread::spawn(move || {
                wa.send(&plain).unwrap();
                wa.send_with_fd(&with, f.as_fd()).unwrap();
                (wa, f)
            })
        };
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
        let (wa, f) = sender.join().unwrap();
        drop(f);
        drop(wa);
        drop(_ra);
        assert!(matches!(rb.recv(), Err(ConnError::Closed)));
    }

    #[cfg(unix)]
    fn tempfile_in_target() -> std::fs::File {
        // One folder per call: tests run at once, and one removing a shared
        // folder while another creates its file made the open fail on macOS.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rpc-conn-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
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

    /// A descriptor arrives close-on-exec on every Unix (Linux with
    /// `MSG_CMSG_CLOEXEC`, Apple systems by a `fcntl` right after).
    #[cfg(unix)]
    #[test]
    fn received_descriptors_are_close_on_exec() {
        use std::os::fd::AsFd;
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (_ra, mut wa) = from_socket(a).unwrap();
        let (mut rb, _wb) = from_socket(b).unwrap();
        let f = tempfile_in_target();
        let with = Frame {
            channel: 1,
            flags: flags::END | flags::HANDLE,
            payload: vec![3; 4],
        };
        wa.send_with_fd(&with, f.as_fd()).unwrap();
        let got = rb.recv().unwrap().handle.unwrap();
        let fl = rustix::io::fcntl_getfd(&got).unwrap();
        assert!(fl.contains(rustix::io::FdFlags::CLOEXEC));
    }

    /// A reader that refuses descriptors never holds one: the kernel
    /// discards it. Shown with the write end of a pipe: once the sender
    /// drops its own copy, the read end sees the end of the stream, which
    /// it would not if a copy had been installed in this process.
    #[cfg(unix)]
    #[test]
    fn a_refusing_reader_never_holds_a_passed_descriptor() {
        use std::os::fd::AsFd;
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (_ra, mut wa) = from_socket(a).unwrap();
        let (mut rb, _wb) = from_socket(b).unwrap();
        rb.refuse_descriptors();
        let (r, w) = rustix::pipe::pipe().unwrap();
        let with = Frame {
            channel: 2,
            flags: flags::END | flags::HANDLE,
            payload: vec![4; 4],
        };
        wa.send_with_fd(&with, w.as_fd()).unwrap();
        drop(w);
        match rb.recv() {
            Err(ConnError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}"),
            other => panic!("{other:?}"),
        }
        rustix::io::ioctl_fionbio(&r, true).unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(
            rustix::io::read(&r, &mut byte),
            Ok(0),
            "a copy of the write end is still open somewhere"
        );
    }

    /// One message with as many copies of one descriptor as the system
    /// lets a sender put in it (found here by trying: doubling, then
    /// halving), sent to a refusing reader, leaves none of them open in
    /// the reader: macOS installs every one, even beyond the room the reader
    /// gave, so the room must hold the largest message. Fails if that
    /// largest message is bigger than the room ([`MOST_PASSED`]).
    #[cfg(unix)]
    #[test]
    fn a_refusing_reader_closes_every_descriptor_of_the_largest_message() {
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
        use std::mem::MaybeUninit;
        use std::os::fd::{AsFd, BorrowedFd};
        let mut out = Vec::new();
        Frame {
            channel: 2,
            flags: flags::END | flags::HANDLE,
            payload: vec![5; 4],
        }
        .encode_into(&mut out)
        .unwrap();
        // Sends `n` copies of `fd` with the frame; `Ok` when the system took
        // the message.
        let send = |s: &std::os::unix::net::UnixStream, fd: BorrowedFd<'_>, n: usize| {
            let fds = vec![fd; n];
            let mut space = vec![MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(n))];
            let mut cmsg = SendAncillaryBuffer::new(&mut space);
            assert!(cmsg.push(SendAncillaryMessage::ScmRights(&fds)));
            rustix::net::sendmsg(
                s,
                &[std::io::IoSlice::new(&out)],
                &mut cmsg,
                SendFlags::empty(),
            )
        };
        let (probe_r, probe_w) = rustix::pipe::pipe().unwrap();
        drop(probe_r);
        let accepted = |n: usize| {
            let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
            send(&a, probe_w.as_fd(), n).is_ok()
        };
        let (mut good, mut bad) = (1, 0);
        let mut n = 1;
        while n <= MOST_PASSED * 4 {
            if accepted(n) {
                good = n;
                n *= 2;
            } else {
                bad = n;
                break;
            }
        }
        assert!(
            bad != 0,
            "the system took a message of {good} descriptors, more than a refusing \
             reader's room of {MOST_PASSED}: no bound is shown"
        );
        while bad - good > 1 {
            let mid = good + (bad - good) / 2;
            if accepted(mid) {
                good = mid;
            } else {
                bad = mid;
            }
        }
        println!("OBSERVED largest message: {good} descriptors (refused at {bad})");
        assert!(good <= MOST_PASSED, "{good} descriptors fit one message");

        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (mut rb, _wb) = from_socket(b).unwrap();
        rb.refuse_descriptors();
        let (r, w) = rustix::pipe::pipe().unwrap();
        assert_eq!(send(&a, w.as_fd(), good).unwrap(), out.len());
        drop(w);
        assert!(matches!(rb.recv(), Err(ConnError::Io(_))));
        rustix::io::ioctl_fionbio(&r, true).unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(
            rustix::io::read(&r, &mut byte),
            Ok(0),
            "a passed copy of the write end is still open in this process"
        );
    }

    /// Apple systems have no `MSG_NOSIGNAL`: the channel's socket is marked
    /// not to raise `SIGPIPE` instead.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn the_socket_raises_no_sigpipe() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let probe = a.try_clone().unwrap();
        let _halves = from_socket(a).unwrap();
        assert!(rustix::net::sockopt::socket_nosigpipe(&probe).unwrap());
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
