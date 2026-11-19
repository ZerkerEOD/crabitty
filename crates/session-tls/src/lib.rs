//! The TLS profile of both network paths, VPN and broker
//! (`docs/specs/supporter-services.md` 5; ADR 0113): TLS 1.3 with mutual
//! RFC 7250 raw public keys on rustls 0.23.46 with aws-lc-rs.
//!
//! - [`client_config`] and [`server_config`] build the configurations of
//!   5.1. Every parameter is restricted in the configuration objects (the
//!   provider's suites, groups and signature algorithms, the protocol
//!   versions, early data, tickets, resumption, ALPN), never by relying on
//!   rustls being built without `tls12` or `ring`: a workspace build turns
//!   those on through other crates (ADR 0131, "WP-0 outcomes"). After every
//!   handshake [`TlsTransport`] checks the negotiated values again.
//! - [`TlsTransport`] is a `session_transport::Transport` over any byte
//!   stream (5.2), with the rekey and lifetime policy of 5.1
//!   ([`ConnPolicy`]) and the exporters of 5.1 (labels `PROTOCOL_CONTEXT`
//!   + suffix; only the four suffixes of 27.2.2 are served).
//! - The private keys stay behind the `KeySigner` seam (4.1): TLS gets
//!   signatures, never key bytes. Nothing here logs, and no `Debug` output
//!   or error text carries key material, exporter values or plaintext.
//!
//! # Full duplex
//! rustls has no split halves, so a connection that reads on one thread
//! and writes on another needs a stream with independent halves and a
//! shutdown handle: [`Duplex`] (for TCP, [`Duplex::tcp`]), passed to
//! [`TlsTransport::connect_with`] / [`TlsTransport::accept_with`]. The
//! fixed-interface constructors [`TlsTransport::connect`] and
//! [`TlsTransport::accept`] take one `Box<dyn ReadWrite>` and are therefore
//! **half duplex** ([`Duplex::half`]): a write waits while a read is
//! blocked, and neither the deadline nor `shutdown` can interrupt a blocked
//! call.
//!
//! # Closing
//! `shutdown` ends both directions at once without sending `close_notify`
//! (it must return promptly even when the peer has stopped reading). A peer
//! that sees the stream end without `close_notify` reads end of file: a cut
//! at a record boundary is indistinguishable from the peer going away, and
//! the attach protocol's framing detects a cut inside a frame. Every byte
//! that is delivered was authenticated.
//!
//! Linked only by the broker client, the session daemon and the session
//! executable (`just session-guards`); never by the GUI.

#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_crypto::{KeyId, KeySigner, PublicKey};
use crabitty_session_transport::{PeerInfo, PeerKind, ShutdownHandle, Transport};

mod config;
mod policy;
mod profile;
mod rpk;
mod transport;
mod watchdog;

#[cfg(test)]
mod profile_tests;

pub use policy::{Clock, ConnPolicy, SystemClock};
pub use profile::TlsProfile;
pub use rustls::{CipherSuite, HandshakeKind, NamedGroup, ProtocolVersion};
pub use transport::Duplex;

/// A byte stream TLS runs over: a TCP socket, or `crabitty_ws::WsStream`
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
    /// Pairing by URI (supporter-services 7.2; J2): the URI pins the daemon
    /// by its 128-bit key id only; any valid P-256 key with that id
    /// (`SHA-256(SEC1)[0..16]`) is accepted, and the caller learns the
    /// whole key from [`TlsTransport::peer_key`].
    KeyId(KeyId),
    /// The short form's first step (7.6; J2): any valid P-256 key, so the
    /// device can show its fingerprint for the user to compare. **Never
    /// send a pairing proof or anything else on such a connection**: the
    /// caller closes it and dials again with [`PinnedKeys::KeyId`] once the
    /// user confirmed.
    Learn,
}

/// Why a TLS operation failed. The texts carry rustls's error descriptions
/// and key ids, never key material.
#[derive(Debug)]
pub enum TlsError {
    /// The underlying stream failed.
    Io(io::Error),
    /// The handshake failed (rustls's alert or error, our text).
    Handshake(String),
    /// The daemon presented a key other than the pinned one ("daemon key
    /// changed"; never auto-accepted, spec 5.1).
    KeyChanged {
        /// The pinned key's id (the current one during a rotation).
        pinned: KeyId,
        /// The presented key's id.
        presented: KeyId,
    },
    /// The handshake deadline passed (spec 5.1: 10 s).
    Timeout,
    /// Refused by the profile: a negotiated value outside 5.1, a ClientHello
    /// over the 6.3 cap, an exporter label outside 27.2.2.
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
/// [`KeySigner`] seam) and the pinned daemon key(s).
pub fn client_config(
    device: Arc<dyn KeySigner>,
    daemon: PinnedKeys,
) -> Result<Arc<rustls::ClientConfig>, TlsError> {
    config::client(device, daemon)
}

/// The server configuration of 5.1: the daemon key and a verifier that
/// accepts any valid P-256 client key, which the daemon looks up in its
/// registry after the handshake.
pub fn server_config(daemon: Arc<dyn KeySigner>) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    config::server(daemon)
}

/// What a finished handshake negotiated, checked against 5.1.
#[derive(Clone, Debug, PartialEq)]
pub struct Negotiated {
    /// Always TLS 1.3.
    pub version: ProtocolVersion,
    /// One of [`TlsProfile::CIPHER_SUITES`].
    pub suite: CipherSuite,
    /// Always [`TlsProfile::GROUP`].
    pub group: NamedGroup,
    /// Always [`TlsProfile::ALPN`].
    pub alpn: Vec<u8>,
    /// The SNI the client sent (server side; always [`TlsProfile::SNI`]).
    pub sni: Option<String>,
    /// Always a full handshake (no resumption).
    pub handshake: HandshakeKind,
    /// The other side's raw public key.
    pub peer_key: PublicKey,
}

/// Counters of one connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// `refresh_traffic_keys` calls made by this end (5.1 rekey policy).
    pub key_updates: u64,
    /// Plaintext bytes written.
    pub bytes_sent: u64,
    /// Plaintext bytes read.
    pub bytes_received: u64,
}

/// A TLS connection as a `session_transport::Transport` (spec 5.2).
pub struct TlsTransport {
    inner: transport::Inner,
}

/// A server-side handshake's result: the transport and the client's key,
/// for the registry lookup (spec 5.1).
pub struct Accepted {
    /// The transport. Until [`TlsTransport::set_peer`] its `PeerInfo`
    /// grants nothing: not admin, read-only ceiling, `device` the client's
    /// key id (an unpaired connection until the registry says otherwise).
    pub transport: TlsTransport,
    /// The client's raw public key.
    pub client_key: PublicKey,
}

/// The exporter of one connection, detached from the transport so a
/// request worker can hold it while the transport sits in its reader thread
/// (sessiond's `ExporterSource`).
#[derive(Clone)]
pub struct ExporterHandle(Arc<transport::Shared>);

impl ExporterHandle {
    /// As [`TlsTransport::exporter`].
    pub fn exporter(
        &self,
        label_suffix: &str,
        context: Option<&[u8]>,
    ) -> Result<[u8; 32], TlsError> {
        self.0.exporter(label_suffix, context)
    }
}

impl std::fmt::Debug for ExporterHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ExporterHandle")
    }
}

impl TlsTransport {
    /// Runs the client handshake over `io` before `deadline`, half duplex
    /// (see the crate documentation, "Full duplex").
    pub fn connect(
        io: Box<dyn ReadWrite>,
        cfg: Arc<rustls::ClientConfig>,
        kind: PeerKind,
        deadline: Instant,
    ) -> Result<Self, TlsError> {
        Self::connect_with(Duplex::half(io), cfg, kind, deadline, ConnPolicy::default())
    }

    /// Runs the server handshake over `io` before `deadline`, half duplex
    /// (see the crate documentation, "Full duplex").
    pub fn accept(
        io: Box<dyn ReadWrite>,
        cfg: Arc<rustls::ServerConfig>,
        kind: PeerKind,
        deadline: Instant,
    ) -> Result<Accepted, TlsError> {
        Self::accept_with(Duplex::half(io), cfg, kind, deadline, ConnPolicy::default())
    }

    /// Runs the client handshake over a full-duplex stream before
    /// `deadline` (at which the stream is shut down), with `policy`.
    /// Fails with [`TlsError::KeyChanged`] when the daemon presents a key
    /// other than the pinned one(s).
    pub fn connect_with(
        io: Duplex,
        cfg: Arc<rustls::ClientConfig>,
        kind: PeerKind,
        deadline: Instant,
        policy: ConnPolicy,
    ) -> Result<Self, TlsError> {
        transport::Inner::connect(io, cfg, kind, deadline, policy).map(|inner| Self { inner })
    }

    /// Runs the server handshake over a full-duplex stream before
    /// `deadline` (at which the stream is shut down), with `policy`. A
    /// ClientHello over [`TlsProfile::CLIENT_HELLO_MAX`] is refused (6.3).
    pub fn accept_with(
        io: Duplex,
        cfg: Arc<rustls::ServerConfig>,
        kind: PeerKind,
        deadline: Instant,
        policy: ConnPolicy,
    ) -> Result<Accepted, TlsError> {
        transport::Inner::accept(io, cfg, kind, deadline, policy).map(|(inner, client_key)| {
            Accepted {
                transport: Self { inner },
                client_key,
            }
        })
    }

    /// The TLS exporter (RFC 8446 7.5) with label
    /// `PROTOCOL_CONTEXT ‖ " " ‖ label_suffix`, 32 bytes. Only the suffixes
    /// of 27.2.2 (`pair v1`, `notify v1`, `join v1`, `rotate v1`); any other
    /// is [`TlsError::Policy`].
    pub fn exporter(
        &self,
        label_suffix: &str,
        context: Option<&[u8]>,
    ) -> Result<[u8; 32], TlsError> {
        self.inner.exporter(label_suffix, context)
    }

    /// The exporter as a handle another thread can keep.
    #[must_use]
    pub fn exporter_handle(&self) -> ExporterHandle {
        ExporterHandle(self.inner.shared())
    }

    /// The other side's raw public key.
    #[must_use]
    pub fn peer_key(&self) -> PublicKey {
        self.inner.peer_key()
    }

    /// What the handshake negotiated (`None` only for the plaintext test
    /// transport).
    #[must_use]
    pub fn negotiated(&self) -> Option<&Negotiated> {
        self.inner.info()
    }

    /// The connection's counters.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.inner.stats()
    }

    /// How long until the lifetime cap closes the connection (5.1: 24 h
    /// after the handshake), for a caller that wants its own timer.
    #[must_use]
    pub fn lifetime_left(&self) -> Duration {
        self.inner.lifetime_left()
    }

    /// Sets the peer as the daemon decided after its registry lookup (5.1).
    pub fn set_peer(&mut self, p: PeerInfo) {
        self.inner.set_peer(p);
    }

    /// Exit test 2's positive control only (spec 23.5): a transport that
    /// does not encrypt, half duplex. Never in a product graph (`just
    /// session-guards`).
    #[cfg(feature = "insecure-test-plaintext")]
    pub fn plaintext_for_tests(
        io: Box<dyn ReadWrite>,
        peer: PeerInfo,
        peer_key: PublicKey,
    ) -> Result<Self, TlsError> {
        Ok(Self::plaintext_duplex_for_tests(
            Duplex::half(io),
            peer,
            peer_key,
        ))
    }

    /// As [`TlsTransport::plaintext_for_tests`], full duplex. Its exporter
    /// is a public hash of the label: insecure on purpose.
    #[cfg(feature = "insecure-test-plaintext")]
    pub fn plaintext_duplex_for_tests(io: Duplex, peer: PeerInfo, peer_key: PublicKey) -> Self {
        Self {
            inner: transport::Inner::plaintext(io, peer, peer_key, ConnPolicy::default()),
        }
    }
}

impl std::fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsTransport")
            .field("kind", &self.inner.peer().kind)
            .field("peer_key_id", &self.inner.peer_key().key_id().hex())
            .finish_non_exhaustive()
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
