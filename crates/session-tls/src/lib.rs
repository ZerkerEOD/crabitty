//! The TLS profile of both network paths, VPN and broker
//! (`docs/specs/supporter-services.md` 5; ADR 0113): TLS 1.3 with mutual
//! RFC 7250 raw public keys on rustls 0.23.46 with aws-lc-rs.
//!
//! # Ownership (spec 27)
//! WP-0 wrote [`TlsProfile`] (the 5.1 constants), [`ReadWrite`] and the
//! types of 27.2.1; everything else is a stub answering
//! [`TlsError::Policy`] with [`NOT_BUILT`] until WP-TLS implements it. The
//! RPK spike that proved the profile works with these exact settings is
//! `tests/rpk_spike.rs` (its signer adapter, SPKI encoding and verifiers
//! are WP-TLS's starting point).
//!
//! Linked only by `hermitty-broker-client`, `hermitty-sessiond` and the
//! session executable (`just session-guards`); never by the GUI.

#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Instant;

use hermitty_crypto::{KeyId, KeySigner, PublicKey};
use hermitty_session_transport::{PeerInfo, PeerKind, ShutdownHandle, Transport};

mod config;
mod profile;
mod transport;

pub use profile::TlsProfile;

/// The text of every WP-0 stub's error.
pub const NOT_BUILT: &str = "not built yet (WP-0 skeleton; WP-TLS)";

/// A byte stream TLS runs over: a TCP socket, or `hermitty_ws::WsStream`
/// for the broker (spec 5.2). Complete.
pub trait ReadWrite: Read + Write + Send {}

impl<T: Read + Write + Send> ReadWrite for T {}

/// The daemon key(s) a client accepts (spec 5.1 "Verifiers", 7.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinnedKeys {
    /// The pinned daemon key.
    One(PublicKey),
    /// During an announced daemon key rotation: the current key and the
    /// announced next key.
    Rotating {
        /// The current key.
        current: PublicKey,
        /// The announced next key.
        next: PublicKey,
    },
}

/// Why a TLS operation failed.
#[derive(Debug)]
pub enum TlsError {
    /// The underlying stream failed.
    Io(io::Error),
    /// The handshake failed (rustls's alert or error, our text).
    Handshake(String),
    /// The daemon presented a key other than the pinned one ("daemon key
    /// changed"; never auto-accepted, spec 5.1).
    KeyChanged {
        /// The pinned key's id.
        pinned: KeyId,
        /// The presented key's id.
        presented: KeyId,
    },
    /// The handshake deadline passed (spec 5.1: 10 s).
    Timeout,
    /// Refused by the profile (or, in the WP-0 skeleton, [`NOT_BUILT`]).
    Policy(&'static str),
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Handshake(m) => write!(f, "TLS handshake failed: {m}"),
            Self::KeyChanged { pinned, presented } => write!(
                f,
                "daemon key changed (pinned {}, presented {})",
                pinned.hex(),
                presented.hex()
            ),
            Self::Timeout => f.write_str("TLS handshake timed out"),
            Self::Policy(w) => write!(f, "refused by the TLS profile: {w}"),
        }
    }
}

impl std::error::Error for TlsError {}

impl From<io::Error> for TlsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The client configuration of 5.1: the device key (through the
/// [`KeySigner`] seam) and the pinned daemon key(s). Stub (WP-TLS).
pub fn client_config(
    device: Arc<dyn KeySigner>,
    daemon: PinnedKeys,
) -> Result<Arc<rustls::ClientConfig>, TlsError> {
    config::client(device, daemon)
}

/// The server configuration of 5.1: the daemon key and a verifier that
/// accepts any valid P-256 client key, which the daemon looks up in its
/// registry after the handshake. Stub (WP-TLS).
pub fn server_config(daemon: Arc<dyn KeySigner>) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    config::server(daemon)
}

/// A TLS connection as a `session_transport::Transport` (spec 5.2).
pub struct TlsTransport {
    inner: transport::Inner,
}

/// A server-side handshake's result: the transport and the client's key,
/// for the registry lookup (spec 5.1).
pub struct Accepted {
    /// The transport, its `PeerInfo` still unset until
    /// [`TlsTransport::set_peer`].
    pub transport: TlsTransport,
    /// The client's raw public key.
    pub client_key: PublicKey,
}

impl TlsTransport {
    /// Runs the client handshake over `io` before `deadline`. Stub.
    pub fn connect(
        io: Box<dyn ReadWrite>,
        cfg: Arc<rustls::ClientConfig>,
        kind: PeerKind,
        deadline: Instant,
    ) -> Result<Self, TlsError> {
        transport::Inner::connect(io, cfg, kind, deadline).map(|inner| Self { inner })
    }

    /// Runs the server handshake over `io` before `deadline`. Stub.
    pub fn accept(
        io: Box<dyn ReadWrite>,
        cfg: Arc<rustls::ServerConfig>,
        kind: PeerKind,
        deadline: Instant,
    ) -> Result<Accepted, TlsError> {
        transport::Inner::accept(io, cfg, kind, deadline).map(|(inner, client_key)| Accepted {
            transport: Self { inner },
            client_key,
        })
    }

    /// The TLS exporter (RFC 8446 7.5) with label
    /// `PROTOCOL_CONTEXT ‖ " " ‖ label_suffix`, 32 bytes. Stub.
    pub fn exporter(
        &self,
        label_suffix: &str,
        context: Option<&[u8]>,
    ) -> Result<[u8; 32], TlsError> {
        self.inner.exporter(label_suffix, context)
    }

    /// The other side's raw public key.
    #[must_use]
    pub fn peer_key(&self) -> PublicKey {
        self.inner.peer_key()
    }

    /// Sets the peer as the daemon decided after its registry lookup (5.1).
    pub fn set_peer(&mut self, p: PeerInfo) {
        self.inner.set_peer(p);
    }

    /// Exit test 2's positive control only (spec 23.5): a transport that
    /// does not encrypt. Never in a product graph (`just session-guards`).
    /// Stub.
    #[cfg(feature = "insecure-test-plaintext")]
    pub fn plaintext_for_tests(
        io: Box<dyn ReadWrite>,
        peer: PeerInfo,
        peer_key: PublicKey,
    ) -> Result<Self, TlsError> {
        transport::Inner::plaintext(io, peer, peer_key).map(|inner| Self { inner })
    }
}

impl Read for TlsTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for TlsTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Transport for TlsTransport {
    fn split_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        self.inner.split_writer()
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
