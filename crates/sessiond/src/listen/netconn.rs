//! The transport the listener hands to the connection layer
//! (supporter-services spec 6.1): a `TlsTransport` with
//! - a **preamble guard**: the first bytes of a network connection must
//!   not be the SSH bridge preamble (a network peer must never pass for an
//!   SSH peer, 6.6); such a connection is shut down unread;
//! - for a connection that paired on the unpaired path (7.3): its
//!   `ClientHello` **replayed** to the connection layer, which negotiates
//!   it again, and the second `ServerHello` that produces **dropped** (the
//!   device already has the first one), so the connection "continues as an
//!   ordinary attach connection";
//! - the listener's bookkeeping released when the connection layer drops
//!   it (the per-device slot, the entry in the listener's live list).

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError};

use crabitty_session_proto::{FRAME_HEADER_LEN, FrameHeader};
use crabitty_session_tls::TlsTransport;
use crabitty_session_transport::preamble::is_preamble_magic;
use crabitty_session_transport::{PeerInfo, ShutdownHandle, Transport};

/// Released when the connection ends.
pub(crate) type Release = Box<dyn Send>;

/// Skips the first frame written (header and body), then passes
/// everything through.
#[derive(Debug, Default)]
pub(crate) struct SkipFirst {
    header: Vec<u8>,
    /// Body bytes still to skip once the header is complete.
    body_left: Option<u64>,
    done: bool,
}

impl SkipFirst {
    /// How many leading bytes of `buf` belong to the skipped frame.
    fn consume(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut used = 0;
        while !self.done && used < buf.len() {
            match self.body_left {
                None => {
                    let need = FRAME_HEADER_LEN - self.header.len();
                    let take = need.min(buf.len() - used);
                    self.header.extend_from_slice(&buf[used..used + take]);
                    used += take;
                    if self.header.len() == FRAME_HEADER_LEN {
                        let mut h = [0u8; FRAME_HEADER_LEN];
                        h.copy_from_slice(&self.header);
                        let fh = FrameHeader::parse(&h).ok_or_else(|| {
                            io::Error::other("the connection layer wrote a malformed frame")
                        })?;
                        self.body_left = Some(u64::from(fh.len));
                        if fh.len == 0 {
                            self.done = true;
                        }
                    }
                }
                Some(left) => {
                    let avail = u64::try_from(buf.len() - used).unwrap_or(u64::MAX);
                    let take = left.min(avail);
                    used += usize::try_from(take).unwrap_or(usize::MAX);
                    let rest = left - take;
                    self.body_left = Some(rest);
                    if rest == 0 {
                        self.done = true;
                    }
                }
            }
        }
        Ok(used)
    }
}

type Skip = Arc<Mutex<SkipFirst>>;

fn write_skipping(skip: Option<&Skip>, w: &mut dyn Write, buf: &[u8]) -> io::Result<usize> {
    let Some(skip) = skip else {
        return w.write(buf);
    };
    let mut s = skip.lock().unwrap_or_else(PoisonError::into_inner);
    if s.done {
        drop(s);
        return w.write(buf);
    }
    let n = s.consume(buf)?;
    if n > 0 {
        // Report the skipped bytes as written; the caller comes back with
        // the rest.
        return Ok(n);
    }
    drop(s);
    w.write(buf)
}

/// A network connection as the connection layer sees it.
pub(crate) struct NetConn {
    inner: TlsTransport,
    /// Bytes to deliver before reading the TLS stream (the replayed hello).
    replay: Vec<u8>,
    replay_at: usize,
    /// The first bytes of the TLS stream, until 8 are checked.
    head: Vec<u8>,
    head_at: usize,
    checked: bool,
    skip: Option<Skip>,
    _release: Vec<Release>,
}

impl std::fmt::Debug for NetConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetConn")
            .field("peer", self.inner.peer())
            .finish_non_exhaustive()
    }
}

impl NetConn {
    /// A connection that paired or was paired already. `hello`: the
    /// `ClientHello` frame read on the unpaired path, replayed (and the
    /// next `ServerHello` dropped); `None` for a connection whose hello the
    /// connection layer reads itself.
    pub(crate) fn new(inner: TlsTransport, hello: Option<Vec<u8>>, release: Vec<Release>) -> Self {
        let (replay, checked, skip) = match hello {
            Some(h) => (h, true, Some(Arc::new(Mutex::new(SkipFirst::default())))),
            None => (Vec::new(), false, None),
        };
        Self {
            inner,
            replay,
            replay_at: 0,
            head: Vec::new(),
            head_at: 0,
            checked,
            skip,
            _release: release,
        }
    }

    /// Reads until the first 8 bytes are in and refuses the preamble.
    fn check_head(&mut self) -> io::Result<()> {
        let mut b = [0u8; FRAME_HEADER_LEN];
        while self.head.len() < FRAME_HEADER_LEN {
            let want = FRAME_HEADER_LEN - self.head.len();
            let n = match self.inner.read(&mut b[..want]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                // End of file before 8 bytes: deliver what came.
                self.checked = true;
                return Ok(());
            }
            self.head.extend_from_slice(&b[..n]);
        }
        let mut first8 = [0u8; FRAME_HEADER_LEN];
        first8.copy_from_slice(&self.head[..FRAME_HEADER_LEN]);
        if is_preamble_magic(&first8) {
            self.inner.shutdown();
            self.head.clear();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "a bridge preamble on a network connection",
            ));
        }
        self.checked = true;
        Ok(())
    }
}

impl Read for NetConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.replay_at < self.replay.len() {
            let n = buf.len().min(self.replay.len() - self.replay_at);
            buf[..n].copy_from_slice(&self.replay[self.replay_at..self.replay_at + n]);
            self.replay_at += n;
            if self.replay_at == self.replay.len() {
                self.replay = Vec::new();
                self.replay_at = 0;
            }
            return Ok(n);
        }
        if !self.checked {
            self.check_head()?;
        }
        if self.head_at < self.head.len() {
            let n = buf.len().min(self.head.len() - self.head_at);
            buf[..n].copy_from_slice(&self.head[self.head_at..self.head_at + n]);
            self.head_at += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl Write for NetConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let skip = self.skip.clone();
        write_skipping(skip.as_ref(), &mut self.inner, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct SplitWriter {
    inner: Box<dyn Write + Send>,
    skip: Option<Skip>,
}

impl Write for SplitWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_skipping(self.skip.as_ref(), &mut self.inner, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Transport for NetConn {
    fn split_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        Ok(Box::new(SplitWriter {
            inner: self.inner.split_writer()?,
            skip: self.skip.clone(),
        }))
    }

    fn shutdown(&self) {
        self.inner.shutdown();
    }

    fn shutdown_handle(&self) -> ShutdownHandle {
        self.inner.shutdown_handle()
    }

    fn peer(&self) -> &PeerInfo {
        self.inner.peer()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::Lane;

    fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut v = FrameHeader {
            len: u32::try_from(body.len()).unwrap(),
            lane: Lane::Control,
            kind,
            flags: 0,
        }
        .to_bytes()
        .to_vec();
        v.extend_from_slice(body);
        v
    }

    /// Writes `data` through the skipper in the given cuts.
    fn through(cuts: &[usize], data: &[u8]) -> Vec<u8> {
        let skip = Arc::new(Mutex::new(SkipFirst::default()));
        let mut out = Vec::new();
        let mut at = 0;
        let mut cut = cuts.iter().cycle();
        while at < data.len() {
            let end = (at + *cut.next().unwrap()).min(data.len());
            let mut part = &data[at..end];
            while !part.is_empty() {
                let n = write_skipping(Some(&skip), &mut out, part).unwrap();
                assert!(n > 0);
                part = &part[n..];
            }
            at = end;
        }
        out
    }

    #[test]
    fn the_first_frame_is_dropped_however_the_writes_are_cut() {
        let first = frame(1, &[7u8; 300]);
        let rest = [frame(2, b"abc"), frame(3, &[]), frame(4, &[9u8; 70_000])].concat();
        let all = [first.clone(), rest.clone()].concat();
        for cuts in [
            &[1usize][..],
            &[3, 5],
            &[8],
            &[307, 1],
            &[308],
            &[309],
            &[4096],
            &[100_000],
        ] {
            assert_eq!(through(cuts, &all), rest, "{cuts:?}");
        }
        // An empty first frame.
        let all = [frame(1, &[]), rest.clone()].concat();
        assert_eq!(through(&[2], &all), rest);
    }

    #[test]
    fn a_malformed_first_frame_is_an_error() {
        let skip = Arc::new(Mutex::new(SkipFirst::default()));
        let mut out = Vec::new();
        let bad = [0u8, 0, 0, 0, 0xEE, 0, 0, 0];
        assert!(write_skipping(Some(&skip), &mut out, &bad).is_err());
    }
}
