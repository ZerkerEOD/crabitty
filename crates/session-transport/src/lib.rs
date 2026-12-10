//! Transports of the attach protocol (`docs/specs/remote-sessions.md` 4.1,
//! 4.2, 7; WP-TRANSPORT).
//!
//! A transport is a reliable, ordered, bidirectional byte stream with
//! [`PeerInfo`]. Phase 5 has the per-user local endpoint (Unix socket,
//! Windows named pipe) and SSH stdio (the system `ssh` with pipes, reaching
//! the remote daemon through the byte-splicing bridge). Nothing listens on
//! TCP. Phase 6 adds TLS and broker transports behind the same trait.
//!
//! - **Local endpoint** ([`Endpoint`], [`Listener`], [`connect_local`]):
//!   Linux and macOS reuse `crabitty_ipc::endpoint` (directory checks,
//!   `flock`, stale socket handling, the peer's credentials); Windows
//!   reuses its named pipe (first instance, remote clients rejected, a DACL
//!   for the user's SID, identity and integrity checks). Every accepted
//!   peer is checked before a byte is read. Other platforms answer
//!   [`TransportError::Unsupported`]. macOS is written and type-checked,
//!   not yet run on a Mac.
//! - **Autostart** ([`Autostart`], [`start_local`]): under
//!   `sessiond.start.lock`, retry, then the installed user unit or a
//!   transient one (Linux, default endpoint with a user manager only), or
//!   the installed launchd agent or a launchd job of its own (macOS, an
//!   endpoint the socket variable does not name), else `<session> daemon
//!   --detach` spawned without `fork`; the daemon calls [`detach`] first.
//!   Root's own service on macOS is always that detached spawn. No system
//!   refuses a service that runs as root ([`root_service_refusal`]).
//! - **SSH** ([`connect_ssh`]): the argv of spec 7.2 ([`ssh_args`]), the
//!   askpass environment ([`ssh_env`], [`ssh_env_removed`]),
//!   [`validate_alias`],
//!   [`validate_remote_command`] and the stderr classifier
//!   ([`classify_ssh_stderr`]). A failed `ssh` surfaces as a read or write
//!   error carrying [`TransportError::Ssh`] ([`ssh_failure`]);
//!   [`ReachKind`] is the verdict in the few kinds a caller acts on.
//! - **Bridge** ([`run_bridge`]): the session executable's `stdio`
//!   subcommand; [`preamble`] is its fixed 64-byte header.
//! - **Askpass** ([`askpass`]): the per-run (or per-attachment) endpoint
//!   `ssh`'s askpass helper reaches; an [`askpass::AskpassServer`] is an
//!   [`AskpassEnv`].

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_config::dirs::AppDirs;
pub use crabitty_session_proto::msg::Role;

pub mod askpass;
// Starting the session daemon at login.
pub mod at_login;
mod bridge;
mod local;
/// Windows: the channel of a live upgrade.
#[cfg(windows)]
pub use local::windows_handoff;
mod net;
pub mod preamble;
pub mod share;
mod ssh;

pub use local::detach;
#[cfg(target_os = "linux")]
pub use local::transient_unit_args;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use local::{agent_file_name, agent_label, launchd_domains, transient_agent_label};
pub use net::{
    BindClass, MAX_ENDPOINT_BYTES, NetEndpoint, check_bind, classify_bind, connect_tcp,
    format_endpoint, parse_endpoint,
};
pub use ssh::{
    QUIET_ENV_REMOVED, SshOptions, connect_ssh_with, remote_words, ssh_args, ssh_env,
    ssh_env_removed, ssh_failure, validate_remote_command,
};

/// Why the session daemon may not run as root on `os` (a
/// `std::env::consts::OS` value), or `None` where it may: on Linux and
/// macOS root runs a service of its own, with its folders from the account
/// database in their real form. Where this says why, the starter refuses
/// before it spawns one and the service refuses before it binds.
#[must_use]
pub fn root_service_refusal(os: &str) -> Option<&'static str> {
    let _ = os;
    None
}

/// What a session daemon says when it is started as SYSTEM on Windows.
pub const SYSTEM_SERVICE_REFUSED: &str =
    "The session daemon does not run as SYSTEM. Start it from your own account.";

/// Why a session daemon whose account is `sid` may not run, or `None`:
/// SYSTEM (`S-1-5-18`) runs none. SYSTEM can still list and reach the
/// sessions of other accounts.
#[must_use]
pub fn system_refusal_for(sid: &str) -> Option<&'static str> {
    (sid == crabitty_ipc::endpoint::SYSTEM_SID).then_some(SYSTEM_SERVICE_REFUSED)
}

/// [`system_refusal_for`] this process's account: Windows only; `None`
/// elsewhere and when the account cannot be read (the bind then fails on
/// its own).
#[must_use]
pub fn system_service_refusal() -> Option<&'static str> {
    #[cfg(windows)]
    {
        crabitty_ipc::endpoint::user_sid()
            .ok()
            .and_then(|sid| system_refusal_for(&sid))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The name of an account's private pipe on Windows:
/// `\\.\pipe\<DIR_NAME>-sessiond-<SID>`, and for an elevated window
/// (Administrators enabled at high integrity) `…-<SID>-admin`, a daemon of
/// its own apart from the account's ordinary one.
#[must_use]
pub fn pipe_name(sid: &str, elevated: bool) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\{}-{}-{sid}{}",
        crabitty_brand::DIR_NAME,
        crabitty_brand::SESSION_SOCKET_NAME,
        if elevated { ADMIN_SUFFIX } else { "" }
    ))
}

/// The end of the private pipe name of an elevated window's own daemon.
pub const ADMIN_SUFFIX: &str = "-admin";

/// Why a transport operation failed.
#[derive(Debug)]
pub enum TransportError {
    /// An I/O error. A second daemon binding a held endpoint gets
    /// `AddrInUse`; [`Listener::accept`] after [`ListenerStopper::stop`]
    /// gets `ConnectionAborted`.
    Io(std::io::Error),
    /// A directory or socket failed the ownership and mode checks (the
    /// path is named).
    Unsafe(PathBuf),
    /// The peer is not this user (closed before a byte was read).
    Peer(String),
    /// No daemon is running (and none was started).
    NotRunning,
    /// SSH failed; the classifier's verdict.
    Ssh(SshFailure),
    /// An SSH alias or remote command failed validation.
    BadAlias(BadAlias),
    /// Not available on this platform.
    Unsupported(&'static str),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Unsafe(p) => write!(f, "refusing unsafe path {}", p.display()),
            Self::Peer(m) => write!(f, "refused peer: {m}"),
            Self::NotRunning => f.write_str("the session daemon is not running"),
            Self::Ssh(s) => write!(f, "ssh failed: {s}"),
            Self::BadAlias(b) => write!(f, "invalid SSH alias: {b:?}"),
            Self::Unsupported(w) => write!(f, "not implemented yet: {w}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<std::io::Error> for TransportError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// The per-user daemon endpoint (spec 4.1): the socket path on Unix, the
/// pipe name on Windows, and the lock files beside a socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Socket path (Unix) or pipe name (Windows).
    pub path: PathBuf,
}

impl Endpoint {
    /// This user's endpoint: `<runtime>/sessiond.sock`, else
    /// `<state>/run-<hash of host name>/sessiond.sock` (Unix; the hash is
    /// 16 hex digits of FNV-1a 64 of the host name, so a home directory
    /// shared over NFS gives each host its own socket); the pipe
    /// `\\.\pipe\<DIR_NAME>-sessiond-<user SID>` (Windows).
    pub fn for_user(dirs: &AppDirs) -> Result<Self, TransportError> {
        local::for_user(dirs)
    }

    /// `<P>_SESSIOND_SOCKET` when set (absolute; its directory checked),
    /// else [`Endpoint::for_user`]. As root the variable is not read and,
    /// when it names another socket, one line on standard error says so
    /// ([`Endpoint::from_lookup_as`]).
    pub fn from_env_or(dirs: &AppDirs) -> Result<Self, TransportError> {
        let (e, ignored) = Self::from_lookup_as(
            dirs,
            &|k| std::env::var_os(k),
            crabitty_privilege::uid::is_root(),
        )?;
        crabitty_config::account::warn_once(&ignored);
        Ok(e)
    }

    /// [`Endpoint::from_lookup`] for a process that runs as root when
    /// `root`: then the environment chooses no path, the endpoint is
    /// [`Endpoint::for_user`]'s (its folders are root's own), and the
    /// override, when set to another socket, is returned as ignored.
    pub fn from_lookup_as(
        dirs: &AppDirs,
        env: &dyn Fn(&str) -> Option<OsString>,
        root: bool,
    ) -> Result<(Self, Vec<crabitty_config::account::Ignored>), TransportError> {
        if !root {
            return Self::from_lookup(dirs, env).map(|e| (e, Vec::new()));
        }
        let own = Self::for_user(dirs)?;
        let ignored = env(&Self::env_var())
            .filter(|v| !v.is_empty() && Path::new(v) != own.path)
            .map(|value| crabitty_config::account::Ignored {
                var: Self::env_var(),
                value,
                used: crabitty_config::account::Used::Path(own.path.clone()),
            })
            .into_iter()
            .collect();
        Ok((own, ignored))
    }

    /// [`Endpoint::from_env_or`] with an explicit environment lookup.
    ///
    /// The override must be absolute (Windows: a `\\.\pipe\` name). On
    /// Linux, when its directory exists, it must already pass the checks
    /// of [`Listener::bind`] ([`TransportError::Unsafe`] naming it); they
    /// are repeated at every bind and connect.
    pub fn from_lookup(
        dirs: &AppDirs,
        env: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self, TransportError> {
        match env(&Self::env_var()).filter(|v| !v.is_empty()) {
            Some(v) => local::check_override(PathBuf::from(v)).map(|path| Self { path }),
            None => Self::for_user(dirs),
        }
    }

    /// `<ENV_PREFIX>_SESSIOND_SOCKET`, the override variable's name.
    #[must_use]
    pub fn env_var() -> String {
        format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX)
    }
}

/// How the peer reached the daemon (spec 7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeerKind {
    /// The local socket or pipe.
    Local,
    /// Through the SSH bridge (the preamble said so).
    Ssh,
    /// Phase 6: TLS with raw public keys.
    Tls,
    /// Phase 6: the hosted broker.
    Broker,
    /// Another account of this machine, let in by the owner's sharing
    /// list. Never an admin; in every rule that looks at the kind it is
    /// treated as the least trusted kind, never as [`PeerKind::Local`].
    Shared,
}

/// Which sessions a peer may see and attach to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Every session of the daemon: every peer that is not
    /// [`PeerKind::Shared`].
    All,
    /// Only the sessions with these names (1 to 64 valid session names).
    /// A name is matched whole; a session created or renamed later under
    /// a listed name is inside the scope, one renamed away is outside.
    Sessions(Vec<String>),
}

impl Scope {
    /// Whether a session called `name` is inside this scope by its name
    /// alone. The daemon adds its own rules for the sessions a shared
    /// peer never sees.
    #[must_use]
    pub fn names(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Sessions(names) => names.iter().any(|n| n == name),
        }
    }
}

/// A paired device (Phase 6; always `None` in Phase 5).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeviceRef {
    /// The device key's id (32 hex digits).
    pub key_id: String,
}

/// Who is on the other end (spec 7.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    /// Transport kind.
    pub kind: PeerKind,
    /// An admin of this daemon (every Phase 5 transport).
    pub admin: bool,
    /// Peer process id (local endpoint; the bridge's pid over SSH).
    pub pid: Option<u32>,
    /// Peer uid (Unix).
    pub uid: Option<u32>,
    /// The SSH client address from the bridge preamble (informational).
    pub bridge_addr: Option<String>,
    /// Phase 6.
    pub device: Option<DeviceRef>,
    /// The highest role this peer may attach with.
    pub role_ceiling: Role,
    /// The sessions this peer may see: [`Scope::All`] for every peer that
    /// is not [`PeerKind::Shared`].
    pub scope: Scope,
    /// The account name of a [`PeerKind::Shared`] peer, as the daemon
    /// resolved it from the peer's uid; `None` for every other kind.
    pub account: Option<String>,
    /// The peer's account as the system names it: its uid on Unix (the
    /// same as [`PeerInfo::uid`]), its security identifier on Windows;
    /// `None` where the transport cannot tell.
    pub account_id: Option<AccountId>,
    /// Windows: the integrity level of the peer's token; `None` elsewhere.
    pub integrity: Option<Integrity>,
}

/// An account as the system names it (a uid, or a Windows security
/// identifier).
pub use crabitty_config::sharing::AccountId;

/// The integrity level of a Windows peer's token, lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Integrity {
    /// Untrusted.
    Untrusted,
    /// Low (a sandboxed process).
    Low,
    /// Medium (an ordinary process of a signed-in person).
    Medium,
    /// High (an elevated process).
    High,
    /// System.
    System,
}

/// The account name a service gives root when root comes in on the
/// service's own socket.
pub const ROOT_ACCOUNT: &str = "root";

impl Integrity {
    /// The level of a mandatory-label RID (low 0x1000, medium 0x2000,
    /// medium plus 0x2100, high 0x3000, system 0x4000 and above).
    #[must_use]
    pub fn from_rid(rid: u32) -> Self {
        use crabitty_ipc::endpoint::{
            INTEGRITY_HIGH, INTEGRITY_LOW, INTEGRITY_MEDIUM, INTEGRITY_SYSTEM,
        };
        match rid {
            r if r >= INTEGRITY_SYSTEM => Self::System,
            r if r >= INTEGRITY_HIGH => Self::High,
            r if r >= INTEGRITY_MEDIUM => Self::Medium,
            r if r >= INTEGRITY_LOW => Self::Low,
            _ => Self::Untrusted,
        }
    }
}

/// What a Windows token says about the account behind it, as the session
/// pipes judge a peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenFacts {
    /// The user SID, canonical text.
    pub sid: String,
    /// The integrity level.
    pub integrity: Integrity,
    /// Administrators is enabled in the token.
    pub admin: bool,
}

/// Who a client of the daemon's private pipe is on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipePeer {
    /// The daemon's own account at the daemon's integrity level: an admin
    /// of the daemon.
    Owner,
    /// An elevated administrator (Administrators enabled, high integrity
    /// or above), the owner's own account at a higher level included: a
    /// guest with root's reach, never an admin of the daemon.
    Administrator,
    /// SYSTEM: a guest with root's reach.
    System,
    /// Anyone else; closed with nothing more read.
    Refused(&'static str),
}

/// Why a peer of the private pipe is refused: a lower integrity level
/// than the daemon's.
pub const LOWER_INTEGRITY: &str = "a lower integrity level than the daemon's";
/// Why a peer of the private pipe is refused: another account that is
/// not an elevated administrator or SYSTEM.
pub const NOT_ADMINISTRATOR: &str = "another account that is not an elevated administrator";

/// Who the client `peer` of the private pipe of a daemon running as `own`
/// is. The order is the rule: a lower integrity level than the daemon's is
/// refused whoever it is (a sandboxed process must never drive a daemon
/// above it); the daemon's own account at the daemon's level is the owner;
/// SYSTEM, and an elevated administrator, are guests with root's reach;
/// anyone else is refused. The system's access list lets only the owner,
/// elevated administrators and SYSTEM open the pipe at all; this decides
/// again from the token the client presented.
#[must_use]
pub fn classify_private(own: &TokenFacts, peer: &TokenFacts) -> PipePeer {
    if peer.integrity < own.integrity {
        return PipePeer::Refused(LOWER_INTEGRITY);
    }
    if peer.sid == own.sid && peer.integrity == own.integrity {
        return PipePeer::Owner;
    }
    if peer.sid == crabitty_ipc::endpoint::SYSTEM_SID {
        return PipePeer::System;
    }
    if peer.admin && peer.integrity >= Integrity::High {
        return PipePeer::Administrator;
    }
    PipePeer::Refused(NOT_ADMINISTRATOR)
}

/// Whether a client of the shared pipe may be judged by the list at all:
/// medium integrity or above (a sandboxed process of a listed account is
/// not that account's person).
#[must_use]
pub fn shared_integrity_ok(peer: Integrity) -> bool {
    peer >= Integrity::Medium
}

/// The name a daemon gives a guest with root's reach on Windows:
/// `DOMAIN\name (administrator)` (the SID when the system has no name for
/// it), or `SYSTEM`.
#[must_use]
pub fn root_guest_label(kind: &PipePeer, name: Option<&str>, sid: &str) -> String {
    match kind {
        PipePeer::System => "SYSTEM".to_owned(),
        _ => format!(
            "{} (administrator)",
            name.filter(|n| !n.is_empty()).unwrap_or(sid)
        ),
    }
}

impl PeerInfo {
    /// Root on the private socket of a service that does not run as root:
    /// a peer from another account ([`PeerKind::Shared`]), never an admin,
    /// read-write, every session, named [`ROOT_ACCOUNT`]. Every guard for
    /// such peers applies to it; no list entry is needed or possible.
    #[must_use]
    pub fn root_guest(pid: Option<u32>) -> Self {
        Self {
            kind: PeerKind::Shared,
            admin: false,
            pid,
            uid: Some(0),
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: Scope::All,
            account: Some(ROOT_ACCOUNT.to_owned()),
            account_id: Some(AccountId::Uid(0)),
            integrity: None,
        }
    }

    /// A guest with root's reach on Windows (an elevated administrator or
    /// SYSTEM on the private pipe): as [`PeerInfo::root_guest`], with no
    /// uid, the name `label` and the root key `#0`, under which a daemon
    /// keeps root, so that every rule for root applies to it.
    #[must_use]
    pub fn root_guest_named(pid: Option<u32>, label: String) -> Self {
        Self {
            uid: None,
            account: Some(label),
            ..Self::root_guest(pid)
        }
    }

    /// An admin peer of `kind` (every Phase 5 transport, spec 7.1, 7.2).
    pub(crate) fn admin(kind: PeerKind, pid: Option<u32>, uid: Option<u32>) -> Self {
        Self {
            kind,
            admin: true,
            pid,
            uid,
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: Scope::All,
            account: None,
            account_id: uid.map(AccountId::Uid),
            integrity: None,
        }
    }
}

impl PeerInfo {
    /// The peer as the daemon records it after a valid bridge preamble on
    /// a connection that [`Listener::accept`] returned (spec 4.2 item 3,
    /// 7.2): `kind` [`PeerKind::Ssh`], `bridge_addr` the preamble's address
    /// (`None` when empty); `pid` (the bridge process), `uid`, `admin`,
    /// `device`, `role_ceiling`, `scope` and `account` unchanged. `accept` itself never reads
    /// a byte, so it always answers [`PeerKind::Local`]; the connection
    /// reader (WP-STREAM) calls this once it has parsed the preamble. The
    /// address is same-uid input: for the access log only, never a
    /// decision input.
    ///
    /// Only a [`PeerKind::Local`] peer can come through the bridge: for any
    /// other peer (a TLS, broker or shared connection whose first bytes
    /// look like a preamble) the peer is returned unchanged, so a network
    /// or shared peer can never make itself an SSH peer (supporter-services spec 6.6 refuses
    /// `EnrollOverSsh` and friends on network paths by kind).
    #[must_use]
    pub fn via_bridge(&self, p: &preamble::Preamble) -> Self {
        if self.kind != PeerKind::Local {
            return self.clone();
        }
        Self {
            kind: PeerKind::Ssh,
            bridge_addr: (!p.addr.is_empty()).then(|| p.addr.clone()),
            ..self.clone()
        }
    }
}

impl PeerInfo {
    /// The peer as a daemon may rely on it: a peer of kind
    /// [`PeerKind::Shared`] is never an admin, whatever the transport
    /// that built it said. Every other peer is returned as it is.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        if self.kind == PeerKind::Shared {
            self.admin = false;
        }
        self
    }
}

/// Ends a [`Transport`] from any thread (spec 26.2): the same as
/// [`Transport::shutdown`] on the transport it came from. A reader or
/// writer blocked in that transport (or in a writer from
/// [`Transport::split_writer`]) returns promptly: reads with end of file,
/// writes with an error. Idempotent; using it after the transport was
/// dropped is harmless. Cloneable, `Send` and `Sync`.
#[derive(Clone)]
pub struct ShutdownHandle(Arc<dyn Fn() + Send + Sync>);

impl ShutdownHandle {
    /// A handle that runs `f`, which must be idempotent (for transports
    /// outside this crate: Phase 6, test doubles).
    pub fn new(f: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Shuts the transport down.
    pub fn shutdown(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for ShutdownHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShutdownHandle")
    }
}

/// A connected transport.
pub trait Transport: std::io::Read + std::io::Write + Send {
    /// A writer that can be moved to another thread (the scheduler) while
    /// this value keeps reading.
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>>;
    /// Shuts both directions down: pending and later reads return end of
    /// file, pending and later writes fail. Idempotent. The SSH transport
    /// also kills and reaps its `ssh` child.
    fn shutdown(&self);
    /// A handle that does [`Transport::shutdown`] from another thread, for
    /// when the transport itself has moved into a reader thread that is
    /// blocked in `read` (the daemon's connection reader, the client's
    /// reader).
    fn shutdown_handle(&self) -> ShutdownHandle;
    /// The peer.
    fn peer(&self) -> &PeerInfo;
}

/// Stops a blocked [`Listener::accept`] from another thread.
#[derive(Clone, Debug, Default)]
pub struct ListenerStopper {
    inner: Option<Arc<local::SysStopper>>,
}

impl ListenerStopper {
    /// Makes the listener's `accept` return (with `ConnectionAborted`),
    /// now and on every later call.
    pub fn stop(&self) {
        if let Some(s) = &self.inner {
            s.stop();
        }
    }
}

/// The daemon's endpoint listener: binds under the single-instance lock,
/// checks every peer before reading a byte.
///
/// Linux: the runtime directory (the endpoint directory's parent) must be
/// ours and not writable by group or others (a shared directory such as
/// `/tmp` is refused); the endpoint directory is created 0700 and must be
/// a real directory of ours without group or other bits; an exclusive
/// `flock` on `<stem>.lock` beside the socket is held for the listener's
/// life (held by another daemon: `Io(AddrInUse)`); a socket left by a
/// crashed daemon is removed only by the lock holder after a refused
/// connect; the socket is made 0600; every accepted peer must have our
/// uid or uid 0 (`SO_PEERCRED`), else it is closed unread and skipped. Our
/// uid is the owner ([`PeerKind::Local`], an admin); uid 0, when we are not
/// root, is [`PeerInfo::root_guest`]. Dropping the listener removes the
/// socket (if it is still the one it bound).
///
/// Windows: the pipe's first instance (`FILE_FLAG_FIRST_PIPE_INSTANCE`;
/// existing: `Io(AddrInUse)`), `PIPE_REJECT_REMOTE_CLIENTS`, an access
/// list with the owner set explicitly, every right for the user's SID and
/// the guest rights (no create-instance right) for elevated
/// administrators and SYSTEM. Each client is identified from its token
/// through impersonation after its first byte ([`classify_private`]): our
/// SID at our integrity level is the owner; an elevated administrator or
/// SYSTEM is [`PeerInfo::root_guest_named`]; anyone else is closed.
#[derive(Debug)]
pub struct Listener {
    sys: local::SysListener,
    stopper: Arc<local::SysStopper>,
}

impl Listener {
    /// Binds the endpoint.
    pub fn bind(e: &Endpoint) -> Result<Self, TransportError> {
        let sys = local::SysListener::bind(&e.path)?;
        let stopper = Arc::new(sys.stopper());
        Ok(Self { sys, stopper })
    }

    /// The next checked connection. Blocks; never reads from the peer (a
    /// peer that stalls or sends garbage cannot delay the next accept: the
    /// daemon's connection reader owns the preamble and handshake
    /// deadlines). After [`ListenerStopper::stop`]:
    /// `Io(ConnectionAborted)`.
    pub fn accept(&mut self) -> Result<Box<dyn Transport>, TransportError> {
        self.sys.accept()
    }

    /// A handle that stops `accept`.
    #[must_use]
    pub fn stopper(&self) -> ListenerStopper {
        ListenerStopper {
            inner: Some(Arc::clone(&self.stopper)),
        }
    }

    /// The endpoint's lock file (`sessiond.lock`), whose exclusive `flock`
    /// this listener holds for as long as it lives: what a live upgrade
    /// passes to the new daemon as a proof that its parent holds the
    /// endpoint.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[must_use]
    pub fn lock_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.sys.lock_fd()
    }
}

/// Whether [`connect_local`] may start the daemon (spec 4.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Autostart {
    /// Never (`ls`, `kill`, hooks).
    Never,
    /// Spawn `<session_binary> daemon --detach` (or start the user unit).
    Spawn {
        /// Absolute path of the session executable.
        session_binary: PathBuf,
    },
}

/// The askpass environment for one `ssh` run (ADR 0105 as amended): the
/// GUI and the in-terminal client hand in an askpass endpoint
/// ([`askpass::AskpassServer`] implements this trait).
pub trait AskpassEnv: Send + Sync {
    /// Variables to set for `ssh` (`SSH_ASKPASS`, `SSH_ASKPASS_REQUIRE`,
    /// the per-run socket variable).
    fn env(&self) -> Vec<(OsString, OsString)>;
}

/// The endpoint's socket and token variables ([`ssh_env`] adds
/// `SSH_ASKPASS` and `SSH_ASKPASS_REQUIRE=force`).
impl AskpassEnv for askpass::AskpassServer {
    fn env(&self) -> Vec<(OsString, OsString)> {
        askpass::AskpassServer::env(self)
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect()
    }
}

/// An SSH destination (spec 7.2).
#[derive(Clone)]
pub struct SshTarget {
    /// The alias (validated with [`validate_alias`]; passed after `--`).
    pub alias: String,
    /// `[session.host."<alias>"] remote_command`, validated; `None`: the
    /// brand's `BINARY_NAME` on the remote `PATH`.
    pub remote_command: Option<String>,
    /// Askpass (Unix); `None` on Windows (batch mode).
    pub askpass: Option<Arc<dyn AskpassEnv>>,
    /// The plugin tool's absolute path (`SSH_ASKPASS`).
    pub tool: PathBuf,
    /// Empty: the remote command is `<remote_command or BINARY_NAME>
    /// sessiond --stdio`. Otherwise exactly these remote words replace it
    /// (`tmux -C attach …` for spec 11.1; [`remote_words`] checks them).
    pub extra: Vec<String>,
    /// Seconds `ssh` waits for the connection to be set up
    /// (`-o ConnectTimeout=<n>`, at least 1); `None`: the user's own
    /// configuration decides. A quiet connection (one that must never ask
    /// anything) has no `askpass` and `Some(4)` here.
    pub connect_timeout: Option<u16>,
}

impl std::fmt::Debug for SshTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshTarget")
            .field("alias", &self.alias)
            .field("remote_command", &self.remote_command)
            .field("askpass", &self.askpass.is_some())
            .field("tool", &self.tool)
            .field("extra", &self.extra)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

/// Connects to this user's daemon, starting it when allowed (spec 4.2).
///
/// The endpoint's directories are checked first ([`Listener`]'s rules; a
/// failure is [`TransportError::Unsafe`]); on Linux and macOS a socket file
/// that is not a socket of ours is refused the same way, and the server's
/// uid must be ours ([`TransportError::Peer`]); on Windows the pipe
/// server's SID and integrity level must be ours. On macOS a socket path
/// longer than the system takes is refused with a sentence that names its
/// folder.
///
/// No daemon ([`TransportError::NotRunning`] with [`Autostart::Never`]):
/// with [`Autostart::Spawn`] the caller takes an exclusive `flock` on
/// `<stem>.start.lock` (waiting up to 5 s for another starter), connects
/// again (the other starter may have succeeded), then starts the daemon:
/// on Linux, when the endpoint is the default `$XDG_RUNTIME_DIR` one and
/// the user manager is reachable, through `systemctl --user start <unit>`
/// when the unit file is installed, else as a transient unit
/// (`systemd-run --user`); otherwise, or when that fails, by spawning
/// `<session_binary> daemon --detach` with null standard input and output,
/// standard error a pipe, and directory `/` (no `fork`; the daemon calls
/// [`detach`]). It waits up to 2 s for the socket.
/// Windows has no start lock (a second daemon loses at the pipe's first
/// instance and exits).
pub fn connect_local(e: &Endpoint, start: Autostart) -> Result<Box<dyn Transport>, TransportError> {
    local::connect(&e.path, &start)
}

/// How [`start_local`] found or started the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Started {
    /// It answered already; nothing was started.
    AlreadyRunning,
    /// The installed systemd user unit (`systemctl --user start`).
    Unit,
    /// A transient systemd user unit (`systemd-run --user`).
    TransientUnit,
    /// The installed launchd agent (macOS: `launchctl bootstrap` and
    /// `kickstart` in the account's domain).
    Agent,
    /// A launchd job of its own for this endpoint (macOS, no installed
    /// agent applies).
    TransientAgent,
    /// `<session_binary> daemon --detach`, spawned by this process.
    Detached,
}

impl Started {
    /// The word `sessiond --start --json` prints.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::AlreadyRunning => "already-running",
            Self::Unit => "unit",
            Self::TransientUnit => "transient-unit",
            Self::Agent => "agent",
            Self::TransientAgent => "transient-agent",
            Self::Detached => "detached",
        }
    }
}

/// Connects to this user's daemon at `e`, starting it as
/// [`connect_local`] with [`Autostart::Spawn`] does when it does not
/// answer, and says how ([`Started`]). On Linux the order is the
/// installed user unit, else a transient user unit (default endpoint
/// with a user manager only), else the detached spawn, so a started
/// daemon never stays in the starter's control group where a user
/// manager exists. On macOS it is the installed launchd agent, else a
/// launchd job of its own, else the detached spawn.
pub fn start_local(
    e: &Endpoint,
    session_binary: &Path,
) -> Result<(Box<dyn Transport>, Started), TransportError> {
    local::start(&e.path, session_binary)
}

/// The systemd user unit directories in which the daemon's unit
/// ([`crabitty_brand::SESSIOND_UNIT_NAME`]) counts as installed, in the
/// order of systemd's user load path (`systemd.unit(5)`, "Unit file load
/// path"): `$XDG_CONFIG_HOME/systemd/user` (else
/// `~/.config/systemd/user`), each of `$XDG_CONFIG_DIRS` (else
/// `/etc/xdg`) with `systemd/user`, `/etc/systemd/user`,
/// `$XDG_DATA_HOME/systemd/user` (else `~/.local/share/systemd/user`),
/// each of `$XDG_DATA_DIRS` (else `/usr/local/share` and `/usr/share`)
/// with `systemd/user`, `/usr/local/lib/systemd/user`,
/// `/usr/lib/systemd/user`. Relative or empty entries are ignored. One
/// list for autostart and for `sessiond --status`.
#[must_use]
pub fn user_unit_dirs(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let abs = |k: &str| {
        env(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    // A colon-separated list; unset or with no usable entry: `default`.
    let list = |k: &str, default: &[&str]| -> Vec<PathBuf> {
        let given: Vec<PathBuf> = env(k)
            .map(|v| {
                std::env::split_paths(&v)
                    .filter(|p| p.is_absolute())
                    .collect()
            })
            .unwrap_or_default();
        if given.is_empty() {
            default.iter().map(PathBuf::from).collect()
        } else {
            given
        }
    };
    let user = |d: PathBuf| d.join("systemd").join("user");
    let home = abs("HOME");
    let config = abs("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));
    let data =
        abs("XDG_DATA_HOME").or_else(|| home.as_ref().map(|h| h.join(".local").join("share")));
    let mut dirs: Vec<PathBuf> = Vec::new();
    dirs.extend(config.map(user));
    dirs.extend(list("XDG_CONFIG_DIRS", &["/etc/xdg"]).into_iter().map(user));
    dirs.push("/etc/systemd/user".into());
    dirs.extend(data.map(user));
    dirs.extend(
        list("XDG_DATA_DIRS", &["/usr/local/share", "/usr/share"])
            .into_iter()
            .map(user),
    );
    dirs.push("/usr/local/lib/systemd/user".into());
    dirs.push("/usr/lib/systemd/user".into());
    dirs
}

/// Whether the daemon's user unit file is in one of [`user_unit_dirs`].
#[must_use]
pub fn user_unit_installed(
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    exists: &dyn Fn(&std::path::Path) -> bool,
) -> bool {
    user_unit_dirs(env)
        .iter()
        .any(|d| exists(&d.join(crabitty_brand::SESSIOND_UNIT_NAME)))
}

/// Runs `ssh` with pipes (spec 7.2's argv) and returns its stdio as a
/// transport. The same as [`connect_ssh_with`] with default options (the
/// system `ssh`, the user's own configuration).
pub fn connect_ssh(t: &SshTarget) -> Result<Box<dyn Transport>, TransportError> {
    connect_ssh_with(t, &SshOptions::default())
}

/// The session executable's `stdio` subcommand: connect (autostarting),
/// send the preamble, splice standard input and output with the socket
/// until either closes.
///
/// The session executable started is this executable
/// (`std::env::current_exe`). The preamble carries the client address of
/// `SSH_CONNECTION`. Nothing but the daemon's bytes reaches standard
/// output; errors go to standard error and exit with status 1.
pub fn run_bridge(e: &Endpoint) -> std::process::ExitCode {
    bridge::run(e)
}

/// The classifier's verdict on a failed `ssh` (spec 7.2's rows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshFailure {
    /// The host key is not known (never auto-accepted).
    HostKeyUnknown,
    /// The host key changed.
    HostKeyChanged,
    /// Authentication failed.
    PermissionDenied,
    /// Connection refused.
    Refused,
    /// Timed out.
    TimedOut,
    /// The host name did not resolve.
    NameNotResolved,
    /// The remote command was not found (exit 127): install guidance.
    CommandNotFound,
    /// Anything else: the last stderr line (sanitised) and the exit code.
    Other {
        /// Last line.
        message: String,
        /// Exit status.
        exit: Option<i32>,
    },
}

/// The verdict in words a person can act on (lower case, no full stop:
/// it follows "ssh failed: "). The in-terminal client and the window say
/// the same words; [`SshFailure::Other`] keeps the SSH exit status.
impl std::fmt::Display for SshFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HostKeyUnknown => f.write_str(
                "the host key is not known (connect once with ssh to check and accept it)",
            ),
            Self::HostKeyChanged => {
                f.write_str("the host key changed (possible attack; check known_hosts)")
            }
            Self::PermissionDenied => f.write_str(
                "permission denied (no usable key in the agent; passwords cannot be asked here)",
            ),
            Self::Refused => f.write_str("connection refused"),
            Self::TimedOut => f.write_str("connection timed out"),
            Self::NameNotResolved => f.write_str("host name not resolved"),
            Self::CommandNotFound => write!(
                f,
                "{} is not installed on the host (or not on its PATH; see session.host.<alias>.remote_command)",
                crabitty_brand::BINARY_NAME
            ),
            Self::Other { message, exit } => match exit {
                Some(c) => write!(f, "{message} (ssh exit status {c})"),
                None => f.write_str(message),
            },
        }
    }
}

/// Why a host did not answer, in the few kinds a caller acts on (a list
/// shows "offline" or "needs sign-in", a search skips the host). The one
/// place that turns an [`SshFailure`] into a kind is `From<&SshFailure>`;
/// the kinds that do not come from `ssh` are set by whoever saw them.
/// [`ReachKind::as_str`] and [`ReachKind::parse`] give the words a plugin
/// receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReachKind {
    /// The host could not be reached: refused, timed out or a name that
    /// did not resolve.
    Offline,
    /// The host wants a password or a key the agent does not hold, and a
    /// quiet connection may not ask for either.
    NeedsSignIn,
    /// The host's key is not in `known_hosts` yet, and it is never
    /// accepted without the person.
    HostKeyUnknown,
    /// The host's key differs from the one in `known_hosts`.
    HostKeyChanged,
    /// The host answered but the program the connection runs there was
    /// not found (exit status 127).
    NoProgram,
    /// The host runs a version too old for what was asked.
    TooOld,
    /// The host runs the program but not the plugin the request is for.
    NoPlugin,
    /// The host's own rules refused the request (an administrator's
    /// choice), not the network.
    Refused,
    /// Anything else.
    Other,
}

impl ReachKind {
    /// Every kind, in the order of the declaration.
    pub const ALL: [Self; 9] = [
        Self::Offline,
        Self::NeedsSignIn,
        Self::HostKeyUnknown,
        Self::HostKeyChanged,
        Self::NoProgram,
        Self::TooOld,
        Self::NoPlugin,
        Self::Refused,
        Self::Other,
    ];

    /// The kind's word (lower case, words joined by `-`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::NeedsSignIn => "needs-sign-in",
            Self::HostKeyUnknown => "host-key-unknown",
            Self::HostKeyChanged => "host-key-changed",
            Self::NoProgram => "no-program",
            Self::TooOld => "too-old",
            Self::NoPlugin => "no-plugin",
            Self::Refused => "refused",
            Self::Other => "other",
        }
    }

    /// The kind [`ReachKind::as_str`] wrote; `None` for any other text
    /// (exact match: no case folding, no spaces).
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == word)
    }
}

impl std::fmt::Display for ReachKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The classifier's verdict as a kind: refused, timed out and a name not
/// resolved are [`ReachKind::Offline`] (a refused connection is the
/// network's answer, not [`ReachKind::Refused`], which is a host's rule);
/// permission denied is [`ReachKind::NeedsSignIn`]; the host key verdicts
/// keep their own kinds; exit 127 is [`ReachKind::NoProgram`]; everything
/// else is [`ReachKind::Other`].
impl From<&SshFailure> for ReachKind {
    fn from(f: &SshFailure) -> Self {
        match f {
            SshFailure::Refused | SshFailure::TimedOut | SshFailure::NameNotResolved => {
                Self::Offline
            }
            SshFailure::PermissionDenied => Self::NeedsSignIn,
            SshFailure::HostKeyUnknown => Self::HostKeyUnknown,
            SshFailure::HostKeyChanged => Self::HostKeyChanged,
            SshFailure::CommandNotFound => Self::NoProgram,
            SshFailure::Other { .. } => Self::Other,
        }
    }
}

/// Classifies `ssh`'s standard error and exit status (spec 7.2, ADR 0105
/// as amended: the rows of the SSH manager's table that matter here, with
/// the same needles and golden texts).
///
/// - Exit 127 is [`SshFailure::CommandNotFound`] (the remote shell did not
///   find the remote command; `ssh` itself never exits 127).
/// - The text rows apply only to exit 255 (or an unknown status), so a
///   remote program's own messages never read as an `ssh` failure; first
///   match in this order: host key changed, revoked (reported as
///   [`SshFailure::Other`], never as unknown), unknown, permission denied,
///   refused, timed out, name not resolved.
/// - Otherwise [`SshFailure::Other`] with the last non-empty line, control
///   and bidirectional-formatting characters removed, at most 256
///   characters.
#[must_use]
pub fn classify_ssh_stderr(stderr: &str, exit: Option<i32>) -> SshFailure {
    ssh::classify(stderr, exit)
}

/// Why an alias was refused (spec 7.2's rule, a whitelist; see
/// [`validate_alias`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BadAlias {
    /// Empty or over 255 bytes.
    Length,
    /// Starts with `-`.
    LeadingDash,
    /// A character outside `[A-Za-z0-9._-]` in the user or host part (a
    /// second `@` included), or outside the word rule of a remote command.
    Character(char),
    /// The user or host part starts with this character instead of an
    /// ASCII letter or digit.
    First(char),
    /// An empty user or host part around `@` (`@host`, `user@`).
    EmptyPart,
    /// A host starting with `[` that is not exactly `[<IPv6 address>]`.
    Ipv6,
    /// Not checked by this build (WP-0 skeleton; no longer returned).
    Unchecked,
}

/// Validates an SSH alias (spec 7.2; the SSH manager's `alias::validate`
/// applies the same rule): 1 to 255 bytes of `[user@]host`, each part
/// `[A-Za-z0-9][A-Za-z0-9._-]*`, or a host `[<IPv6 address>]`. Everything
/// else (shell syntax, `%`, `+`, `:` outside brackets, whitespace,
/// control and non-ASCII characters) is refused, because `ssh` may pass
/// the host to a local shell through `%h` (CVE-2023-51385 class).
pub fn validate_alias(a: &str) -> Result<(), BadAlias> {
    ssh::validate_alias(a)
}

#[cfg(test)]
mod pipe_peer_tests {
    use super::*;

    fn t(sid: &str, integrity: Integrity, admin: bool) -> TokenFacts {
        TokenFacts {
            sid: sid.into(),
            integrity,
            admin,
        }
    }

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const OTHER: &str = "S-1-5-21-1-2-3-1002";

    /// Broken, this shows a lower integrity level let in (a sandbox of the
    /// owner driving the daemon), another ordinary account let in, an
    /// administrator made an admin of the daemon instead of a guest, or
    /// the owner refused.
    #[test]
    fn the_private_pipe_tells_owner_administrator_system_and_others_apart() {
        let own = t(ME, Integrity::Medium, false);
        assert_eq!(classify_private(&own, &own), PipePeer::Owner);
        assert_eq!(
            classify_private(&own, &t(ME, Integrity::Low, false)),
            PipePeer::Refused(LOWER_INTEGRITY)
        );
        assert_eq!(
            classify_private(&own, &t(OTHER, Integrity::Medium, false)),
            PipePeer::Refused(NOT_ADMINISTRATOR)
        );
        // Administrators enabled but not elevated is not enough, nor is
        // high integrity without it.
        assert_eq!(
            classify_private(&own, &t(OTHER, Integrity::Medium, true)),
            PipePeer::Refused(NOT_ADMINISTRATOR)
        );
        assert_eq!(
            classify_private(&own, &t(OTHER, Integrity::High, false)),
            PipePeer::Refused(NOT_ADMINISTRATOR)
        );
        assert_eq!(
            classify_private(&own, &t(OTHER, Integrity::High, true)),
            PipePeer::Administrator
        );
        // The owner's own elevated window is an administrator here.
        assert_eq!(
            classify_private(&own, &t(ME, Integrity::High, true)),
            PipePeer::Administrator
        );
        assert_eq!(
            classify_private(&own, &t("S-1-5-18", Integrity::System, true)),
            PipePeer::System
        );
        // An elevated window's own daemon: its owner at high integrity;
        // the account's ordinary process is below it.
        let elevated = t(ME, Integrity::High, true);
        assert_eq!(classify_private(&elevated, &elevated), PipePeer::Owner);
        assert_eq!(
            classify_private(&elevated, &t(ME, Integrity::Medium, false)),
            PipePeer::Refused(LOWER_INTEGRITY)
        );
        // SYSTEM at a lower level than the daemon's is still refused.
        assert_eq!(
            classify_private(&elevated, &t("S-1-5-18", Integrity::Medium, false)),
            PipePeer::Refused(LOWER_INTEGRITY)
        );
    }

    /// Broken, this shows an integrity RID read as the wrong level, or a
    /// low-integrity guest judged by the list.
    #[test]
    fn integrity_levels_come_from_their_rids() {
        assert_eq!(Integrity::from_rid(0), Integrity::Untrusted);
        assert_eq!(Integrity::from_rid(0x1000), Integrity::Low);
        assert_eq!(Integrity::from_rid(0x2000), Integrity::Medium);
        assert_eq!(Integrity::from_rid(0x2100), Integrity::Medium);
        assert_eq!(Integrity::from_rid(0x3000), Integrity::High);
        assert_eq!(Integrity::from_rid(0x4000), Integrity::System);
        assert_eq!(Integrity::from_rid(0x5000), Integrity::System);
        assert!(!shared_integrity_ok(Integrity::Low));
        assert!(shared_integrity_ok(Integrity::Medium));
        assert!(shared_integrity_ok(Integrity::High));
    }

    /// Broken, this shows a guest with root's reach named wrongly, made
    /// an admin, given a uid, or kept under another key than root's.
    #[test]
    fn a_guest_with_roots_reach_is_named_and_keyed_as_root() {
        assert_eq!(
            root_guest_label(&PipePeer::Administrator, Some("PC1\\ada"), OTHER),
            "PC1\\ada (administrator)"
        );
        assert_eq!(
            root_guest_label(&PipePeer::Administrator, None, OTHER),
            format!("{OTHER} (administrator)")
        );
        assert_eq!(
            root_guest_label(&PipePeer::System, Some("NT AUTHORITY\\SYSTEM"), "S-1-5-18"),
            "SYSTEM"
        );
        let p = PeerInfo::root_guest_named(Some(7), "PC1\\ada (administrator)".into());
        assert_eq!(p.kind, PeerKind::Shared);
        assert!(!p.admin);
        assert_eq!(p.uid, None);
        assert_eq!(p.account_id, Some(AccountId::Uid(0)));
        assert_eq!(p.role_ceiling, Role::ReadWrite);
        assert_eq!(p.scope, Scope::All);
        assert_eq!(p.account.as_deref(), Some("PC1\\ada (administrator)"));
    }

    /// Broken, this shows a daemon allowed to run as SYSTEM, an ordinary
    /// account refused, or the elevated window's pipe the same as the
    /// ordinary one.
    #[test]
    fn system_runs_no_daemon_and_an_elevated_window_has_its_own_pipe() {
        assert_eq!(system_refusal_for("S-1-5-18"), Some(SYSTEM_SERVICE_REFUSED));
        assert_eq!(system_refusal_for(ME), None);
        let plain = pipe_name(ME, false);
        let admin = pipe_name(ME, true);
        assert_eq!(
            plain.to_string_lossy(),
            format!(
                r"\\.\pipe\{}-{}-{ME}",
                crabitty_brand::DIR_NAME,
                crabitty_brand::SESSION_SOCKET_NAME
            )
        );
        assert_eq!(
            admin.to_string_lossy(),
            format!("{}{ADMIN_SUFFIX}", plain.to_string_lossy())
        );
    }
}

#[cfg(test)]
mod refusal_tests {
    /// A root service is refused nowhere; checked on every system.
    /// Broken, this would show root's own service refused again on macOS
    /// (or on Linux) before it binds.
    #[test]
    fn a_root_service_is_refused_on_no_system() {
        assert_eq!(super::root_service_refusal("linux"), None);
        assert_eq!(super::root_service_refusal("macos"), None);
        assert_eq!(super::root_service_refusal("windows"), None);
    }
}

// Unix only: systemd user units, with Unix paths throughout.
#[cfg(all(test, unix))]
mod unit_dir_tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    #[test]
    fn user_unit_dirs_follow_the_xdg_variables_and_systemds_order() {
        let env = |k: &str| match k {
            "HOME" => Some(OsString::from("/home/u")),
            "XDG_CONFIG_HOME" => Some(OsString::from("/cfg")),
            "XDG_DATA_HOME" => Some(OsString::from("relative/ignored")),
            _ => None,
        };
        let want: Vec<PathBuf> = [
            "/cfg/systemd/user",
            "/etc/xdg/systemd/user",
            "/etc/systemd/user",
            "/home/u/.local/share/systemd/user",
            "/usr/local/share/systemd/user",
            "/usr/share/systemd/user",
            "/usr/local/lib/systemd/user",
            "/usr/lib/systemd/user",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(super::user_unit_dirs(&env), want);
        // The lists, in their order; relative entries are skipped, and a
        // list with none left is the default.
        let lists = |k: &str| match k {
            "HOME" => Some(OsString::from("/home/u")),
            "XDG_CONFIG_DIRS" => Some(OsString::from("/opt/xdg:rel")),
            "XDG_DATA_DIRS" => Some(OsString::from("/usr/share/gnome:/usr/share")),
            _ => None,
        };
        let got = super::user_unit_dirs(&lists);
        assert_eq!(got[1], Path::new("/opt/xdg/systemd/user"));
        assert_eq!(got[2], Path::new("/etc/systemd/user"));
        assert_eq!(got[4], Path::new("/usr/share/gnome/systemd/user"));
        assert_eq!(got[5], Path::new("/usr/share/systemd/user"));
        assert_eq!(got.len(), 8);
        let only_relative = |k: &str| match k {
            "XDG_DATA_DIRS" => Some(OsString::from("a:b")),
            _ => None,
        };
        assert!(
            super::user_unit_dirs(&only_relative)
                .contains(&PathBuf::from("/usr/local/share/systemd/user"))
        );
        let unit =
            Path::new("/home/u/.local/share/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        assert!(super::user_unit_installed(&env, &|p| p == unit));
        assert!(!super::user_unit_installed(&env, &|_| false));
    }
}

#[cfg(test)]
mod reach_kind_tests {
    use super::{ReachKind, SshFailure};

    /// Broken, this shows a verdict of `ssh` landing in the wrong kind: a
    /// host that wants a password called offline (or the other way
    /// round), a refused connection taken for a host's own rule, a host
    /// key verdict hidden in "other", or a missing program not told apart.
    #[test]
    fn every_ssh_verdict_maps_to_the_kind_it_names() {
        let cases = [
            (SshFailure::Refused, ReachKind::Offline),
            (SshFailure::TimedOut, ReachKind::Offline),
            (SshFailure::NameNotResolved, ReachKind::Offline),
            (SshFailure::PermissionDenied, ReachKind::NeedsSignIn),
            (SshFailure::HostKeyUnknown, ReachKind::HostKeyUnknown),
            (SshFailure::HostKeyChanged, ReachKind::HostKeyChanged),
            (SshFailure::CommandNotFound, ReachKind::NoProgram),
            (
                SshFailure::Other {
                    message: "kex_exchange_identification: Connection closed".into(),
                    exit: Some(255),
                },
                ReachKind::Other,
            ),
            (
                SshFailure::Other {
                    message: String::new(),
                    exit: None,
                },
                ReachKind::Other,
            ),
        ];
        for (failure, kind) in &cases {
            assert_eq!(ReachKind::from(failure), *kind, "{failure:?}");
        }
    }

    /// Broken, this shows a kind whose word does not read back as itself,
    /// two kinds sharing a word, a word other than the nine the plugin
    /// interface names, or a stray word (another case, a space) read as a
    /// kind.
    #[test]
    fn the_nine_words_read_back_and_nothing_else_does() {
        let words: Vec<&str> = ReachKind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(
            words,
            [
                "offline",
                "needs-sign-in",
                "host-key-unknown",
                "host-key-changed",
                "no-program",
                "too-old",
                "no-plugin",
                "refused",
                "other",
            ]
        );
        for k in ReachKind::ALL {
            assert_eq!(ReachKind::parse(k.as_str()), Some(k));
            assert_eq!(k.to_string(), k.as_str());
        }
        for bad in [
            "",
            "Offline",
            "OFFLINE",
            " offline",
            "offline ",
            "needs sign-in",
            "needs_sign_in",
            "no-app",
            "audit-off",
            "offline-timeout",
            "unknown",
        ] {
            assert_eq!(ReachKind::parse(bad), None, "{bad:?}");
        }
    }
}
