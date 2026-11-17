//! `TlsTransport`'s connection (spec 5.2: one rustls connection behind a
//! mutex, socket I/O outside the lock), rekey and lifetime policy. Stub
//! (WP-TLS): no value of [`Inner`] is ever built, so its I/O methods are
//! unreachable in the skeleton and answer errors.

use std::io::{self, Write};
use std::sync::Arc;
use std::time::Instant;

use hermitty_crypto::PublicKey;
use hermitty_session_transport::{PeerInfo, PeerKind, ShutdownHandle};

use crate::{NOT_BUILT, ReadWrite, TlsError};

pub(crate) struct Inner {
    peer: PeerInfo,
    peer_key: PublicKey,
}

fn not_built() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, NOT_BUILT)
}

impl Inner {
    pub(crate) fn connect(
        _io: Box<dyn ReadWrite>,
        _cfg: Arc<rustls::ClientConfig>,
        _kind: PeerKind,
        _deadline: Instant,
    ) -> Result<Self, TlsError> {
        Err(TlsError::Policy(NOT_BUILT))
    }

    pub(crate) fn accept(
        _io: Box<dyn ReadWrite>,
        _cfg: Arc<rustls::ServerConfig>,
        _kind: PeerKind,
        _deadline: Instant,
    ) -> Result<(Self, PublicKey), TlsError> {
        Err(TlsError::Policy(NOT_BUILT))
    }

    #[cfg(feature = "insecure-test-plaintext")]
    pub(crate) fn plaintext(
        _io: Box<dyn ReadWrite>,
        _peer: PeerInfo,
        _peer_key: PublicKey,
    ) -> Result<Self, TlsError> {
        Err(TlsError::Policy(NOT_BUILT))
    }

    pub(crate) fn exporter(
        &self,
        _label_suffix: &str,
        _context: Option<&[u8]>,
    ) -> Result<[u8; 32], TlsError> {
        Err(TlsError::Policy(NOT_BUILT))
    }

    pub(crate) fn peer_key(&self) -> PublicKey {
        self.peer_key.clone()
    }

    pub(crate) fn set_peer(&mut self, p: PeerInfo) {
        self.peer = p;
    }

    pub(crate) fn peer(&self) -> &PeerInfo {
        &self.peer
    }

    pub(crate) fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(not_built())
    }

    pub(crate) fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(not_built())
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        Err(not_built())
    }

    pub(crate) fn split_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        Err(not_built())
    }

    pub(crate) fn shutdown(&self) {}

    pub(crate) fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle::new(|| {})
    }
}
