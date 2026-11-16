//! The attach protocol's client (`docs/specs/remote-sessions.md` 6, 10;
//! WP-CLIENT, with WP-MIRROR's [`mirror`], [`blobs`] and [`history`] and
//! WP-TMUXI's [`tmux`]).
//!
//! The GUI, the in-terminal client, control commands and tests use this
//! crate directly; the GUI reaches it through the core's
//! `session::SessionConnector`, which the GUI executable implements with
//! [`Connection`] and [`AttachedSession`].
//!
//! WP-0 skeleton: the types and signatures are fixed (spec 26.2); every
//! operation answers [`ClientError::Unsupported`] until the packages
//! implement them. [`NoPrediction`] is complete.

#![forbid(unsafe_code)]

use std::sync::Arc;

use hermitty_core::Waker;
use hermitty_core::session::{
    ChannelId, ClientAnswer, ConnectionState, IntentId, Presence, SessionInfoView, SessionLink,
    SessionUpdate, ViewMode,
};
use hermitty_session_proto::intent::{Intent, Launch};
use hermitty_session_proto::msg::{
    Area, AttachParams, ClientKind, ControlMsg, SessionInfo, SessionTarget,
};
use hermitty_session_transport::Transport;

pub mod blobs;
pub mod history;
pub mod mirror;
pub mod tmux;

pub use blobs::BlobCache;
pub use mirror::Mirror;

/// Why a client operation failed.
#[derive(Debug)]
pub enum ClientError {
    /// The transport failed.
    Transport(hermitty_session_transport::TransportError),
    /// The daemon broke the protocol (a cap, an unnegotiated message).
    Protocol(hermitty_session_proto::ProtoError),
    /// The daemon refused the hello (versions, limits).
    Refused(String),
    /// The daemon answered `Error`.
    Daemon {
        /// Code.
        code: hermitty_session_proto::msg::ErrorCode,
        /// Message (sanitised).
        message: String,
    },
    /// Timed out.
    Timeout,
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported(&'static str),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => e.fmt(f),
            Self::Protocol(e) => e.fmt(f),
            Self::Refused(m) => write!(f, "the daemon refused: {m}"),
            Self::Daemon { code, message } => write!(f, "{code:?}: {message}"),
            Self::Timeout => f.write_str("the daemon did not answer in time"),
            Self::Unsupported(w) => write!(f, "not implemented yet: {w}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// What a client says in its hello (spec 6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloOptions {
    /// Client kind.
    pub client_kind: ClientKind,
    /// Feature bits offered.
    pub features: u64,
    /// Largest frame accepted.
    pub max_frame: u32,
    /// This build's version (for messages).
    pub app_version: String,
    /// The client intends to resume.
    pub resume: bool,
}

/// A control-only request of spec 6.4 (a [`ControlMsg`] request variant).
pub type ControlRequest = ControlMsg;
/// Its reply (`Done`, the request's own reply variant, or `Error`).
pub type ControlReply = ControlMsg;

/// What to attach to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachKind {
    /// An existing session.
    Existing(SessionTarget),
    /// A new session.
    New {
        /// Name.
        name: Option<String>,
        /// First pane.
        launch: Launch,
        /// Initial size.
        size: Option<Area>,
    },
}

/// An attach request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachRequest {
    /// Target.
    pub kind: AttachKind,
    /// Parameters (role, view, area, …; `resume` is filled by the client).
    pub params: AttachParams,
}

/// One connection to a daemon after the hello exchange.
#[derive(Debug)]
pub struct Connection {
    _skeleton: (),
}

impl Connection {
    /// Runs the hello exchange on a transport.
    ///
    /// WP-0 skeleton: refused (WP-CLIENT).
    pub fn open(t: Box<dyn Transport>, h: HelloOptions) -> Result<Self, ClientError> {
        let _ = (t, h);
        Err(ClientError::Unsupported("handshake (WP-CLIENT)"))
    }

    /// `ListSessions`.
    ///
    /// WP-0 skeleton: refused (WP-CLIENT).
    pub fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        let _ = dormant;
        Err(ClientError::Unsupported("list (WP-CLIENT)"))
    }

    /// A control-only request and its reply.
    ///
    /// WP-0 skeleton: refused (WP-CLIENT).
    pub fn control(&mut self, c: ControlRequest) -> Result<ControlReply, ClientError> {
        let _ = c;
        Err(ClientError::Unsupported("control requests (WP-CLIENT)"))
    }

    /// Attaches; the result reconnects by itself (spec 6.10, 6.11).
    ///
    /// WP-0 skeleton: refused (WP-CLIENT).
    pub fn attach(
        self,
        r: AttachRequest,
        waker: Arc<dyn Waker>,
    ) -> Result<AttachedSession, ClientError> {
        let _ = (r, waker);
        Err(ClientError::Unsupported("attach (WP-CLIENT)"))
    }
}

/// An attached session: the core's [`SessionLink`] for the GUI, and the
/// in-terminal client's model.
#[derive(Debug)]
pub struct AttachedSession {
    _skeleton: (),
}

impl SessionLink for AttachedSession {
    fn info(&self) -> SessionInfoView {
        SessionInfoView {
            name: String::new(),
            host: String::new(),
            alias: None,
            role: hermitty_core::session::Role::ReadWrite,
            view: ViewMode::Follow,
            state: ConnectionState::Closed("not implemented yet (WP-CLIENT)".into()),
            tmux: false,
        }
    }
    fn send_intent(&self, i: Intent) -> IntentId {
        let _ = i;
        IntentId(0)
    }
    fn take_updates(&self) -> Vec<SessionUpdate> {
        Vec::new()
    }
    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        let _ = (cols, rows, cell_px);
    }
    fn presence(&self, p: Presence) {
        let _ = p;
    }
    fn answer(&self, a: ClientAnswer) {
        let _ = a;
    }
    fn set_view(&self, v: ViewMode) {
        let _ = v;
    }
    fn open_channel(&self, plugin: &str, name: &str) -> Result<ChannelId, String> {
        let _ = (plugin, name);
        Err("plugin channels are not implemented yet".into())
    }
    fn channel_send(&self, c: ChannelId, bytes: Vec<u8>) {
        let _ = (c, bytes);
    }
    fn detach(&self) {}
}

/// Predictive local echo (Phase 8; spec 6.8). Only [`NoPrediction`] exists
/// in Phase 5; overlays never enter the mirror engine.
pub trait EchoPredictor: Send {
    /// Input bytes sent with `input_seq`.
    fn sent(&mut self, input_seq: u32, bytes: &[u8]);
    /// The daemon acknowledged input up to `input_ack`.
    fn acknowledged(&mut self, input_ack: u32);
}

/// No prediction (complete).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoPrediction;

impl EchoPredictor for NoPrediction {
    fn sent(&mut self, _: u32, _: &[u8]) {}
    fn acknowledged(&mut self, _: u32) {}
}
